// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Storage-version bucket sweeper (`cladefsctl sweep-storage`):
//!
//! 1. **Offline 13 -> 15 conversion** (bucket layout 45 -> 47, with every host and collector
//!    stopped): reads layout 45 (the one place that does, hotbed question 744), validates the
//!    entire bucket before writing anything, and flips `metadata.json` once zero layout-45 objects
//!    remain.
//! 2. **Online 14 -> 15 sweep** (bucket layout 46 -> 47 on a bucket already ratcheted to storage
//!    15 with `storage_versions` still containing 14, model-checked by `spec_models::host_lease`):
//!    - Snapshots every `<C>head` with its exact ETag *before* sending any lease challenge.
//!    - Cleanly closed cells (`open_host == None`) are converted with zero lease pings via
//!      conditional CAS against the snapshotted `<C>head` ETag (skipping untouched on conflict).
//!    - Unclosed cells (`open_host == Some(host)`) trigger a single challenger-writes
//!      `hosts/<host>/{ping,pong}` check per unique host:
//!      - Live host reporting the cell open -> skip the cell and its transitive ancestors.
//!      - Live host reporting the cell closed -> safe to clear `open_host` and convert via CAS.
//!      - Timed-out host (crashed or partitioned) -> freeze the old epoch (`epoch + 1` +
//!        `EpochState`) via CAS on the snapshotted ETag, then convert.
//!    - Signs each epoch it takes: the CAS names this run in `open_host`, by an ID drawn at random
//!      that no host has and nobody answers for, and another CAS clears it once the epoch's first
//!      state counts. A run that dies or fails between the two leaves a cell whose `open_host` times
//!      out, as a crashed host's does, and the next run takes it over the same way.
//!    - Skips a cell mid-take whose `open_host` is not set, whatever its age: a `cladefs_wasm`
//!      client's take, a hand-over's whose target has not opened the cell yet, or what a run of a
//!      build before left. Nothing tells whether its taker is gone.
//!    - Shrinks `metadata.json`'s `storage_versions` to `{CURRENT_STORAGE}` only once a listing
//!      confirms zero layout-46 objects remain (concurrent layout-47 writes by online hosts are
//!      permitted).

use crate::bucket::{self, Bucket, Created, Meta, Updated, Version};
use crate::host_lease::{self, HostStatus};
use crate::identity::{self, Identity, Registry};
use crate::keys::{CachingKms, CellKeys, Ring, RingView};
use crate::layout::{self, CellId, EpochState, Head, Joined, Kind, Mirror, Record};
use crate::layout::{Reference, Retired};
use crate::metadata::Metadata;
use crate::objectid::BlockTaker;
use crate::passed::CollectorLease;
use crate::{Error, checkpoint, evidence, head, object, states};
use extent_frame::{KeyId, Keys, Secret};
use formats::gates::{CONVERTED_STORAGE, CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};
use futures::stream::{self, StreamExt as _, TryStreamExt as _};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

/// The bucket layout of [`CONVERTED_STORAGE`] (storage 13, offline conversion).
const FROM_13: formats::Format = formats::Format::new("bucket layout", 45, 45);

/// The bucket layout of [`OLDEST_WRITABLE_STORAGE`] (storage 14, online sweep).
const FROM_14: formats::Format = formats::Format::new("bucket layout", 46, 46);

const _: () = assert!(
    CONVERTED_STORAGE == 13
        && OLDEST_WRITABLE_STORAGE == 14
        && CURRENT_STORAGE == 15
        && layout::FORMAT.oldest == 46
        && layout::FORMAT.current == 47,
    "the storage version or the bucket layout changed: update bucket_cell::upgrade"
);

/// Default grace period after `metadata.json` is ratcheted before online `sweep-storage`
/// treats `open_host == None` layout-46 heads as closed (3 × the daemon's 20 s ratchet poll
/// interval, giving live pre-ratchet daemons time to observe storage 15 and stamp `open_host`;
/// review #2016 #7816).
pub const DEFAULT_RATCHET_SETTLE: Duration = Duration::from_secs(60);

/// How [`convert`] goes over a bucket.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Says what it would do, or what blocks it, writing nothing (not even lease pings).
    pub dry_run: bool,
    /// How many objects it converts at once: at least 1.
    pub at_once: usize,
    /// How long an online sweep waits for a host to answer `hosts/<id>/ping` before treating the
    /// host as crashed or partitioned.
    pub lease_wait: Duration,
    /// How often an online sweep polls `hosts/<id>/pong` while waiting.
    pub lease_poll: Duration,
    /// Minimum age of `metadata.json` (by the bucket's clock) before layout-46 heads with
    /// `open_host == None` are treated as closed rather than skipped as potentially still open on
    /// a pre-ratchet daemon that has not yet polled `metadata.json` (review #2016 #7816).
    pub ratchet_settle: Duration,
    /// When set by a Falsim guest driver built without `falsim_cov` (e.g. `--config=musl-x86_64`),
    /// emit `sweep_online_*` coverage probes directly through `buggify::falsim_device` so
    /// exploration coverage checks and scheduling triggers remain active without enabling SanCov
    /// or changing production `cladefsctl` behavior.
    pub emit_falsim_probes: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            at_once: 16,
            lease_wait: host_lease::DEFAULT_WAIT,
            lease_poll: host_lease::DEFAULT_CHECK_POLL,
            ratchet_settle: DEFAULT_RATCHET_SETTLE,
            emit_falsim_probes: false,
        }
    }
}

fn sweep_probe(emit_falsim_probes: bool, name: &str) {
    #[cfg(all(target_os = "linux", not(madsim)))]
    if emit_falsim_probes {
        crate::buggify::falsim_device::probe(name);
        return;
    }
    let _ = emit_falsim_probes; // Used only on Linux non-MadSim Falsim driver runs.
    crate::buggify::probe(name);
}

/// An object or cell it did not convert, and why.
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
    /// Those converted before, by an earlier run or already at the current layout.
    pub already: u64,
    /// Cells skipped during an online sweep (open on a live host, ancestor of an open cell,
    /// active WAL/ephemeral/reader-pin, or modified concurrently).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Left>,
    /// The cells and objects it could not convert (missing keys, corrupt bytes, or offline-mode
    /// blockers).
    pub blocked: Vec<Left>,
    /// The objects that failed during writing.
    pub failed: Vec<Left>,
    /// The keys that are none of cladefs's, left as they are.
    pub unknown: Vec<String>,
    /// Whether the bucket is cleanly at this build's storage version (`storage_versions == [15]`).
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
    wal_peer: Option<layout::v46::WalPeer>,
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
            wal_peer: self.wal_peer.map(Into::into),
            open_host: None,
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

/// Whether what says `version` first is to be converted from `from`, or is already current.
fn is_old(version: u32, from: formats::Format) -> Result<bool, Error> {
    match version {
        version if version == from.current => Ok(true),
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
fn converted_frame(
    key: &str,
    bytes: &[u8],
    keys: &impl Keys,
    from: formats::Format,
) -> Result<Vec<u8>, Error> {
    let converted = reframed(key, bytes, keys, from, layout::FORMAT.current)?;
    let kind = layout::kind(key);
    if let Kind::Checkpoint { .. } = kind {
        let same = checkpoint::decode_under_with_key(&converted, keys)?
            == checkpoint::decode_of(bytes, keys, from)?;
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
        Kind::Kek { .. }
        | Kind::Decommissioned { .. }
        | Kind::HostLeasePing { .. }
        | Kind::HostLeasePong { .. } => Form::Same,
        Kind::Unknown => Form::Unknown,
    }
}

/// What became of an object.
enum Outcome {
    Converted,
    Already,
    /// Deleted since it was listed.
    Gone,
    /// Concurrently modified during an online sweep.
    Raced,
}

/// Writes `bytes` over the object at `key`, unless it changed since it was read, at `version`.
async fn write(
    bucket: &impl Bucket,
    key: &str,
    bytes: Vec<u8>,
    version: &Version,
    online: bool,
) -> Result<Outcome, Error> {
    match bucket::update(bucket, key, bytes, version).await? {
        Updated::Updated(_) => Ok(Outcome::Converted),
        Updated::Changed if online => Ok(Outcome::Raced),
        Updated::Changed => {
            Err(Error::Read(format!("{key}: written meanwhile: is every host stopped?")))
        }
    }
}

/// Converts the object at `key`, which isn't framed; or, not to be written, sees that it can be.
async fn convert_plain(
    bucket: &impl Bucket,
    key: &str,
    from: formats::Format,
    written: bool,
    online: bool,
) -> Result<Outcome, Error> {
    let Some(object) = bucket::get(bucket, key).await? else { return Ok(Outcome::Gone) };
    if !is_old(version(&object.bytes)?, from)? {
        read_plain(key, &object.bytes)?;
        return Ok(Outcome::Already);
    }
    let converted = match layout::kind(key) {
        Kind::Head { cell } => {
            let record = if from == FROM_13 {
                layout::decode::<Record45>(&object.bytes)?.converted()
            } else {
                Record::decode(cell, &object.bytes)?
            };
            record.encode_for_storage(CURRENT_STORAGE)?.1
        }
        _ => stamped(&object.bytes, layout::FORMAT.current)?,
    };
    read_plain(key, &converted)?;
    match written {
        true => write(bucket, key, converted, &object.meta.version, online).await,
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

async fn framed(bucket: &impl Bucket, key: &str, from: formats::Format) -> Result<Framed, Error> {
    let Some(tail) = object::tail(bucket, key).await? else { return Ok(Framed::Gone) };
    Ok(match is_old(version(tail.footer())?, from)? {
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
    from: formats::Format,
    written: bool,
    online: bool,
) -> Result<Outcome, Error> {
    let Some(object) = bucket::get(bucket, key).await? else { return Ok(Outcome::Gone) };
    // Converted since it was found old, by another sweep.
    if !is_old(version(extent_frame::footer(&object.bytes, keys)?)?, from)? {
        return Ok(Outcome::Already);
    }
    let converted = converted_frame(key, &object.bytes, keys, from)?;
    match written {
        true => write(bucket, key, converted, &object.meta.version, online).await,
        false => Ok(Outcome::Converted),
    }
}

/// The records of a bucket's cells (offline storage-13 mode), and those that keep it from being
/// converted.
async fn records_13(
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
                if !is_old(version(&object.bytes)?, FROM_13)? {
                    return Ok(Ok(Record::decode(cell, &object.bytes)?));
                }
                let record: Record45 = layout::decode(&object.bytes)?;
                FROM_13.check(record.format).map_err(|_| Error::BucketFormat(record.format))?;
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

/// Snapshot of one cell's `<C>head` taken before sending any host-lease pings (online mode).
struct SnapHead {
    key: String,
    version: Version,
    format: u32,
    record: Record,
}

/// Reads every `<C>head` in `listed` with its exact ETag (online storage-14->15 mode).
async fn snapshot_heads_online(
    bucket: &impl Bucket,
    listed: &[Meta],
    options: Options,
) -> Result<(HashMap<CellId, SnapHead>, Vec<Left>), Error> {
    let heads = listed.iter().filter_map(|meta| match layout::kind(&meta.key) {
        Kind::Head { cell } => Some((cell, meta.key.as_str())),
        _ => None,
    });
    let read: Vec<Option<(CellId, Result<SnapHead, Left>)>> = stream::iter(heads)
        .map(|(cell, key)| async move {
            let Some(object) = bucket::get(bucket, key).await? else { return Ok(None) };
            let left = |why: String| Left { key: key.to_owned(), why };
            let parsed = || -> Result<SnapHead, Error> {
                let format = version(&object.bytes)?;
                let record = Record::decode(cell, &object.bytes)?;
                Ok(SnapHead { key: key.to_owned(), version: object.meta.version, format, record })
            };
            Ok::<_, Error>(Some((cell, parsed().map_err(|err| left(err.to_string())))))
        })
        .buffer_unordered(options.at_once.max(1))
        .try_collect()
        .await?;
    let (mut snaps, mut blocked) = (HashMap::new(), Vec::new());
    for (cell, result) in read.into_iter().flatten() {
        match result {
            Ok(snap) => drop(snaps.insert(cell, snap)),
            Err(left) => blocked.push(left),
        }
    }
    blocked.sort_by(|a, b| a.key.cmp(&b.key));
    Ok((snaps, blocked))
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

/// Unwraps `cell`'s full `Ring` from its own record (for `states::freeze` when reclaiming a
/// timed-out or mid-take cell).
async fn cell_ring(
    bucket: &impl Bucket,
    kms: &Arc<CachingKms>,
    cell: CellId,
    record: &Record,
) -> Result<Arc<Ring>, Error> {
    let Joined::Head(head) = Head::joined(cell, record.clone(), None)? else {
        return Err(Error::Corrupt(format!("{cell}: a record behind no state")));
    };
    let keys = CellKeys::of(cell, &head, kms.clone());
    crate::keys::ring(bucket, &keys, cell, &head, false).await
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
        Ok::<_, Error>(cell_ring(bucket, kms, holder, record).await?.of(cell.id))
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

/// The framed objects of `keys` still to be converted from `from`, by cell, each with the keys of
/// its own: none is written yet. Counts the others in `report`, and says there what blocks these.
async fn reframing<'a>(
    bucket: &impl Bucket,
    kms: impl AsyncFnOnce() -> Result<Arc<CachingKms>, Error>,
    framed_keys: impl IntoIterator<Item = &'a str>,
    records: &HashMap<CellId, Record>,
    from: formats::Format,
    online: bool,
    options: Options,
    report: &mut Report,
) -> Result<BTreeMap<CellId, Reframing<'a>>, Error> {
    let at_once = options.at_once.max(1);
    let mut looking = stream::iter(framed_keys)
        .map(|key| async move { (key, framed(bucket, key, from).await) })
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
    // Avoid resolving KMS keys via `named()` when identity/registry itself already failed
    // validation, or in offline all-or-nothing mode when any prior blocker/failure exists
    // (review #2037 #7961).
    let identity_broken = report
        .blocked
        .iter()
        .chain(report.failed.iter())
        .any(|left| left.key == layout::IDENTITY || left.key == layout::BUCKETS);
    if old.is_empty()
        || identity_broken
        || (!online && (!report.blocked.is_empty() || !report.failed.is_empty()))
    {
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
            Some(err) if lacking.peek().is_some() => {
                let left = Left {
                    key: layout::head(*cell),
                    why: format!(
                        "the keys of its objects can't be had: {err}. If its tenant was shredded, \
                         have the collector of the build before delete them"
                    ),
                };
                if is_permanent_blocker(err) {
                    report.blocked.push(left);
                } else {
                    report.failed.push(left);
                }
            }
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

/// Whether `err` is a permanent data/format/key blocker rather than a bucket I/O, request-refusal,
/// or concurrency failure (review #2036 #7956, review #2037 #7960).
fn is_permanent_blocker(err: &Error) -> bool {
    match err {
        Error::Read(_) | Error::Raced => false,
        Error::Refused(refused) => {
            matches!(refused.refusal, bucket::Refusal::Unreadable | bucket::Refusal::Gated(_))
        }
        _ => true,
    }
}

/// Counts `outcome`, that of `key`'s conversion, in `report`.
///
/// Transient bucket I/O, request-refusal, and race errors go to `report.failed`; permanent
/// validation/format/key errors go to `report.blocked` so callers can distinguish corruption from
/// retryable or write-refused failures.
fn count(report: &mut Report, key: &str, outcome: Result<Outcome, Error>) {
    match outcome {
        Ok(Outcome::Converted) => {
            *report.converted.entry(layout::kind(key).name()).or_default() += 1;
        }
        Ok(Outcome::Already) => report.already += 1,
        Ok(Outcome::Gone) => {}
        Ok(Outcome::Raced) => report.skipped.push(Left {
            key: key.to_owned(),
            why: "changed concurrently during online sweep".to_owned(),
        }),
        Err(err) if is_permanent_blocker(&err) => {
            report.blocked.push(Left { key: key.to_owned(), why: err.to_string() });
        }
        Err(err) => {
            report.failed.push(Left { key: key.to_owned(), why: err.to_string() });
        }
    }
}

/// Converts `keys`, plain objects, if they are to be `written`, counting each.
async fn convert_all_plain(
    bucket: &impl Bucket,
    keys: impl IntoIterator<Item = &str>,
    from: formats::Format,
    written: bool,
    online: bool,
    options: Options,
    report: &mut Report,
) {
    let mut converting = stream::iter(keys)
        .map(|key| async move { (key, convert_plain(bucket, key, from, written, online).await) })
        .buffer_unordered(options.at_once.max(1));
    while let Some((key, outcome)) = converting.next().await {
        count(report, key, outcome);
    }
}

/// Converts the framed objects of `cells`, if they are to be `written`, counting each.
async fn convert_all_framed(
    bucket: &impl Bucket,
    cells: &BTreeMap<CellId, Reframing<'_>>,
    from: formats::Format,
    written: bool,
    online: bool,
    options: Options,
    report: &mut Report,
) {
    let objects = cells.values().flat_map(|of| of.objects.iter().map(|&(key, _)| (key, &of.keys)));
    let mut converting = stream::iter(objects)
        .map(|(key, keys)| async move {
            (key, convert_framed(bucket, key, keys, from, written, online).await)
        })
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

async fn named(bucket: &impl Bucket, from: formats::Format) -> Result<Named, Error> {
    let read = async |key: &str| {
        let Some(object) = bucket::get(bucket, key).await? else { return Ok(None) };
        is_old(version(&object.bytes)?, from)?;
        stamped(&object.bytes, layout::FORMAT.current).map(Some)
    };
    let identity = read(layout::IDENTITY).await?.map(|bytes| identity::parse(&bytes));
    let registry = read(layout::BUCKETS).await?.map(|bytes| identity::parse_registry(&bytes));
    Ok(Named { identity: identity.transpose()?, registry: registry.transpose()? })
}

/// Converts `bucket` to this build's storage version (`CURRENT_STORAGE`, `storage_versions == [15]`).
///
/// - A bucket already cleanly at `CURRENT_STORAGE` with no older `storage_versions` returns
///   `done: true` immediately.
/// - A bucket at [`CONVERTED_STORAGE`] (13) is converted offline, all-or-nothing, requiring every
///   host and collector to be stopped.
/// - A bucket ratcheted to `CURRENT_STORAGE` (15) whose `storage_versions` still lists storage 14
///   is swept **online** alongside live hosts using `Record::open_host` and `host_lease::check`:
///   open cells and their ancestors are skipped, crashed hosts' cells are reclaimed after lease
///   timeout by freezing their old epoch, and `storage_versions` is shrunk to `[15]` once zero
///   layout-46 objects remain.
/// - A bucket at storage 14 (not yet ratcheted to 15) is refused, instructing the operator to
///   upgrade hosts and run `cladefsctl ratchet` first so live hosts read layout 47.
pub async fn convert(
    bucket: &impl Bucket,
    kms: impl AsyncFnOnce(Named) -> Result<Arc<CachingKms>, Error>,
    options: Options,
) -> Result<Report, Error> {
    let Some(object) = bucket::get(bucket, layout::METADATA).await? else {
        return Err(Error::Read(format!("no {}: no bucket this converts", layout::METADATA)));
    };
    let metadata = Metadata::decode(&object.bytes)?;
    if metadata.storage == CURRENT_STORAGE {
        if metadata.storage_versions.iter().all(|&v| v == CURRENT_STORAGE) {
            return Ok(Report { done: true, ..Report::default() });
        }
        if metadata.storage_versions.iter().any(|&v| v < OLDEST_WRITABLE_STORAGE) {
            formats::gates::check_readable_storage(
                *metadata.storage_versions.first().expect("non-empty storage_versions"),
            )?;
        }
        return convert_online_14(bucket, kms, object.meta.modified, options).await;
    }
    if metadata.storage == CONVERTED_STORAGE {
        return convert_offline_13(bucket, kms, metadata, object.meta.version, options).await;
    }
    if metadata.storage == OLDEST_WRITABLE_STORAGE {
        return Err(Error::Read(format!(
            "the bucket is at storage {}, not {CURRENT_STORAGE}: upgrade all hosts and run \
             `cladefsctl ratchet` first so live hosts read layout {} before sweeping",
            metadata.storage,
            layout::FORMAT.current
        )));
    }
    formats::gates::check_readable_storage(metadata.storage)?;
    unreachable!("all storage versions handled")
}

/// Offline all-or-nothing conversion from storage 13 (layout 45) to storage 15 (layout 47).
async fn convert_offline_13(
    bucket: &impl Bucket,
    kms: impl AsyncFnOnce(Named) -> Result<Arc<CachingKms>, Error>,
    metadata: Metadata,
    metadata_version: Version,
    options: Options,
) -> Result<Report, Error> {
    let listed = bucket::list(bucket, "").await?;
    let (records, blocked) = records_13(bucket, &listed, options).await?;
    if !blocked.is_empty() {
        return Ok(Report { blocked, ..Report::default() });
    }

    let of = |wanted: Form| {
        listed.iter().map(|meta| meta.key.as_str()).filter(move |key| form(key) == wanted)
    };
    // Everything is converted once, to throw away, before anything is written.
    let mut would =
        Report { unknown: of(Form::Unknown).map(str::to_owned).collect(), ..Report::default() };
    convert_all_plain(bucket, of(Form::Plain), FROM_13, false, false, options, &mut would).await;
    let kms = async || kms(named(bucket, FROM_13).await?).await;
    let framed =
        reframing(bucket, kms, of(Form::Framed), &records, FROM_13, false, options, &mut would)
            .await?;
    if would.blocked.is_empty() && would.failed.is_empty() {
        convert_all_framed(bucket, &framed, FROM_13, false, false, options, &mut would).await;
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

    let is_head = |key: &&str| matches!(layout::kind(key), Kind::Head { .. });
    convert_all_plain(
        bucket,
        of(Form::Plain).filter(is_head),
        FROM_13,
        true,
        false,
        options,
        &mut report,
    )
    .await;
    let others = of(Form::Plain).filter(|key| !is_head(key));
    convert_all_plain(bucket, others, FROM_13, true, false, options, &mut report).await;
    let old: usize = framed.values().map(|of| of.objects.len()).sum();
    report.already += of(Form::Framed).count().saturating_sub(old) as u64;
    convert_all_framed(bucket, &framed, FROM_13, true, false, options, &mut report).await;
    report.blocked.sort_by(|a, b| a.key.cmp(&b.key));
    report.failed.sort_by(|a, b| a.key.cmp(&b.key));
    if !report.failed.is_empty() || !report.blocked.is_empty() {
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
    if !report.failed.is_empty() || !report.blocked.is_empty() {
        return Ok(report);
    }
    let converted = Metadata {
        storage: CURRENT_STORAGE,
        storage_versions: [CURRENT_STORAGE].into(),
        ..metadata
    };
    write(bucket, layout::METADATA, converted.encode()?, &metadata_version, false).await?;
    report.done = true;
    Ok(report)
}

/// Resolution of one cell during an online storage-14 -> 15 sweep.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CellState {
    Closed,
    ConfirmedClosed,
    TimedOut,
    SkipOpen(String),
    SkipAncestor(String),
}

impl CellState {
    fn is_skipped(&self) -> bool {
        matches!(self, Self::SkipOpen(_) | Self::SkipAncestor(_))
    }
}

/// Whether anything but the newest state may read `cell`'s checkpoint at segment `at`: a version
/// that `head`, whose state this run wrote and counted, names there, or a keeper under the cell's
/// references. Those are listed now, after that state counted, as a collector's pass lists them
/// after it read the states (rules `clones_refer_first` and `references_relisted`): a fork writes
/// its reference before it reads whether its version is named, so one not listed yet finds that it
/// is not, and gives up. This run's listing of the bucket is from before, and misses a fork made
/// since.
async fn still_needed(
    bucket: &impl Bucket,
    cell: CellId,
    head: &Head,
    at: u64,
) -> Result<bool, Error> {
    Ok(head.versions.iter().any(|version| version.at == at)
        || crate::refs::list(bucket, cell).await?.holds(at))
}

enum FreezeOutcome {
    Done,
    Raced,
    Failed,
}

/// Completes a synthetic freeze on `claimed` (`states::freeze` + optional new-key active
/// checkpoint migration + `states::create` + `states::count`, then `open_host`, which names this
/// run, cleared by [`clear_claim`]), so active layout-46 checkpoints
/// are written at a brand-new immutable key `layout::checkpoint(cell, seg, target_epoch)` rather
/// than overwritten in place while concurrent readers may cache the old tail (review #2006 #7772).
#[allow(
    clippy::too_many_arguments,
    reason = "internal helper takes explicit parameters without an extra wrapper struct"
)]
async fn finish_freeze(
    bucket: &impl Bucket,
    cell: CellId,
    snap_key: &str,
    claimed: &head::Held,
    ring: &Arc<Ring>,
    framed_plan: &BTreeMap<CellId, Reframing<'_>>,
    superseded: &mut BTreeSet<String>,
    report: &mut Report,
) -> Result<FreezeOutcome, Error> {
    let target_epoch = claimed.head.epoch;
    let target_holder = claimed.head.holder;
    let mut frozen = match states::freeze(bucket, cell, claimed, ring, false).await {
        Ok(f) => f,
        Err(Error::Fenced | Error::Raced) => {
            report.skipped.push(Left {
                key: snap_key.to_owned(),
                why: "fenced by concurrent opener while freezing".to_owned(),
            });
            return Ok(FreezeOutcome::Raced);
        }
        Err(err) => {
            report.failed.push(Left { key: snap_key.to_owned(), why: err.to_string() });
            return Ok(FreezeOutcome::Failed);
        }
    };

    // Migrate an active layout-46 checkpoint to a brand-new key under `target_epoch` before
    // publishing `EpochState(target_epoch, 0)` (review #2006 #7772).
    let mut migrated: Option<(String, u64)> = None;
    if let Some((ckpt_seg, ckpt_ep)) = frozen.head.checkpoint
        && ckpt_ep != target_epoch
    {
        let old_ckpt_key = layout::checkpoint(cell, ckpt_seg, ckpt_ep);
        if let Some(reframing) = framed_plan.get(&cell)
            && reframing.objects.iter().any(|(k, _)| *k == old_ckpt_key)
            && let Some(obj) = bucket::get(bucket, &old_ckpt_key).await?
        {
            let new_bytes =
                match converted_frame(&old_ckpt_key, &obj.bytes, &reframing.keys, FROM_14) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        report.failed.push(Left { key: old_ckpt_key, why: err.to_string() });
                        return Ok(FreezeOutcome::Failed);
                    }
                };
            let new_ckpt_key = layout::checkpoint(cell, ckpt_seg, target_epoch);
            match bucket::create(bucket, &new_ckpt_key, new_bytes).await? {
                Created::Created(_) => {}
                Created::Exists(_) => {
                    report.skipped.push(Left {
                        key: snap_key.to_owned(),
                        why: "checkpoint key created concurrently during online sweep".to_owned(),
                    });
                    return Ok(FreezeOutcome::Raced);
                }
            }
            frozen.head.checkpoint = Some((ckpt_seg, target_epoch));
            migrated = Some((old_ckpt_key, ckpt_seg));
        }
    }

    let state = EpochState::of(&frozen.head, target_epoch, 0);
    if let Err(err) = states::create(bucket, cell, &state).await {
        report
            .failed
            .push(Left { key: layout::state(cell, target_epoch, 0), why: err.to_string() });
        return Ok(FreezeOutcome::Failed);
    }

    match states::count(bucket, cell, (target_epoch, target_holder)).await {
        Ok(()) => {
            if let Some((old_ckpt_key, ckpt_seg)) = migrated {
                *report.converted.entry("checkpoint").or_default() += 1;
                if !still_needed(bucket, cell, &frozen.head, ckpt_seg).await? {
                    match bucket.delete(&old_ckpt_key).await {
                        Ok(()) | Err(bucket::Error::NotFound) => {
                            superseded.insert(old_ckpt_key);
                        }
                        Err(err) => {
                            log::warn!(
                                "cladefs: deleting superseded layout-46 checkpoint {old_ckpt_key}: \
                                 {err}"
                            );
                        }
                    }
                }
            }
            clear_claim(bucket, snap_key, claimed, report).await
        }
        Err(Error::Fenced) => {
            report.skipped.push(Left {
                key: snap_key.to_owned(),
                why: "fenced by concurrent opener while freezing".to_owned(),
            });
            Ok(FreezeOutcome::Raced)
        }
        Err(err) => {
            report.failed.push(Left { key: snap_key.to_owned(), why: err.to_string() });
            Ok(FreezeOutcome::Failed)
        }
    }
}

/// Ends this run's take of a cell, its head as `claimed` left it: clears the `open_host` that names
/// this run (`spec_models::host_lease` rules `clear_after_state` and `clear_cas_on_claim`). Left
/// set, by a failure here or before, it has the next run take the cell over.
async fn clear_claim(
    bucket: &impl Bucket,
    snap_key: &str,
    claimed: &head::Held,
    report: &mut Report,
) -> Result<FreezeOutcome, Error> {
    let record = Record::of(&claimed.head);
    let Some(swaps) = record.swaps.checked_add(1).filter(|&swaps| swaps < u64::MAX) else {
        report
            .failed
            .push(Left { key: snap_key.to_owned(), why: "head swaps exhausted".to_owned() });
        return Ok(FreezeOutcome::Failed);
    };
    let (_, bytes) =
        Record { swaps, open_host: None, ..record }.encode_for_storage(CURRENT_STORAGE)?;
    match bucket::update(bucket, snap_key, bytes, claimed.version()).await? {
        Updated::Updated(_) => Ok(FreezeOutcome::Done),
        Updated::Changed => {
            report.skipped.push(Left {
                key: snap_key.to_owned(),
                why: "head changed concurrently during online sweep".to_owned(),
            });
            Ok(FreezeOutcome::Raced)
        }
    }
}

/// Online sweep of a storage-15 bucket whose `storage_versions` still lists storage 14.
async fn convert_online_14<K>(
    bucket: &impl Bucket,
    kms: K,
    metadata_modified: u64,
    options: Options,
) -> Result<Report, Error>
where
    K: AsyncFnOnce(Named) -> Result<Arc<CachingKms>, Error>,
{
    bucket.ratchet().raise(CURRENT_STORAGE)?;
    // What this run signs its takes with: of a host's form, but no host's, so a ping of it is never
    // answered (`spec_models::host_lease` rule `sign_sweep_claim`).
    let sweep_id = bucket.random_u64() | 1;
    let listed = bucket::list(bucket, "").await?;
    let (snaps, mut head_blocked) = snapshot_heads_online(bucket, &listed, options).await?;

    // Check whether enough time has elapsed since `metadata.json` was ratcheted for live
    // pre-ratchet daemons to observe storage 15 and stamp `open_host` (review #2016 #7816).
    let settle_ms = u64::try_from(options.ratchet_settle.as_millis()).unwrap_or(u64::MAX);
    let ratchet_settled =
        settle_ms == 0 || metadata_modified.saturating_add(settle_ms) <= bucket.now();

    // Collect cells with active ReaderPins from the listing.
    let pinned: BTreeSet<CellId> = listed
        .iter()
        .filter_map(|meta| match layout::kind(&meta.key) {
            Kind::ReaderPin { parent, .. } => Some(parent),
            _ => None,
        })
        .collect();

    // Classify every snapshotted cell and identify unique `open_host` IDs to challenge.
    let mut states: HashMap<CellId, CellState> = HashMap::new();
    let mut hosts_to_check: BTreeSet<u64> = BTreeSet::new();
    for (&cell, snap) in &snaps {
        let r = &snap.record;
        if r.deleted() {
            states.insert(cell, CellState::Closed);
        } else if r.ephemeral_owner.is_some() {
            states.insert(cell, CellState::SkipOpen("ephemeral cell on host".to_owned()));
        } else if r.promoting.is_some() {
            states.insert(cell, CellState::SkipOpen("cell being promoted".to_owned()));
        } else if r.wal_peer.is_some() {
            states.insert(cell, CellState::SkipOpen("active Peer WAL backup".to_owned()));
        } else if pinned.contains(&cell) {
            states
                .insert(cell, CellState::SkipOpen("active read-only open (reader pin)".to_owned()));
        } else if let Some(host) = r.open_host {
            if options.dry_run {
                states.insert(
                    cell,
                    CellState::SkipOpen(format!(
                        "open on host {} (dry run: lease not pinged)",
                        base32_id::Short(host)
                    )),
                );
            } else {
                hosts_to_check.insert(host);
            }
        } else if !ratchet_settled && snap.format == FROM_14.current && !r.shredded && r.epoch > 0 {
            states.insert(
                cell,
                CellState::SkipOpen(
                    "waiting for pre-ratchet daemons to observe storage 15 and stamp open_host"
                        .to_owned(),
                ),
            );
        } else {
            states.insert(cell, CellState::Closed);
        }
    }

    // Send one challenger-writes ping per unique `open_host` AFTER snapshotting all heads
    // (`spec_models::host_lease` rule `snapshot_head_before_challenge`). An inconclusive check
    // on one host skips only that host's cells rather than aborting the whole sweep (review #2016
    // #7814).
    if !hosts_to_check.is_empty() {
        let checked: Vec<(u64, Result<HostStatus, Error>)> = stream::iter(hosts_to_check)
            .map(|host| async move {
                let status =
                    host_lease::check(bucket, host, options.lease_wait, options.lease_poll).await;
                (host, status)
            })
            .buffer_unordered(options.at_once.max(1))
            .collect()
            .await;

        for (host, status) in checked {
            match status {
                Ok(HostStatus::Alive(pong)) => {
                    // Any cell explicitly reported open in `pong` is marked SkipOpen; a
                    // `truncated` pong applies ONLY to cells whose `open_host == Some(host)`
                    // (review #2006 #7775).
                    for (&cell, snap) in &snaps {
                        let open_on_host = (snap.record.open_host == Some(host) && pong.truncated)
                            || pong.contains(cell);
                        if open_on_host {
                            states.insert(
                                cell,
                                CellState::SkipOpen(format!(
                                    "open on live host {}",
                                    base32_id::Short(host)
                                )),
                            );
                        } else if snap.record.open_host == Some(host) && !states.contains_key(&cell)
                        {
                            states.insert(cell, CellState::ConfirmedClosed);
                        }
                    }
                }
                Ok(HostStatus::TimedOut) => {
                    for (&cell, snap) in &snaps {
                        if snap.record.open_host == Some(host) && !states.contains_key(&cell) {
                            states.insert(cell, CellState::TimedOut);
                        }
                    }
                }
                Err(err) => {
                    for (&cell, snap) in &snaps {
                        if snap.record.open_host == Some(host)
                            && !states.get(&cell).is_some_and(CellState::is_skipped)
                        {
                            states.insert(
                                cell,
                                CellState::SkipOpen(format!(
                                    "host lease check inconclusive for {}: {err}",
                                    base32_id::Short(host)
                                )),
                            );
                        }
                    }
                }
            }
        }
    }

    // Inspect newest `EpochState` for every non-skipped live persistent cell BEFORE ancestor
    // propagation and dry-run validation so we:
    // - Skip EVERY non-TimedOut mid-take cell (persistent handover, paused storage-14 take,
    //   live `cladefs_wasm` mid-take, or a freeze that a sweep of a build before left unsigned)
    //   without touching `copy`, colliding on `EpochState`, or declaring `done: true` (review #2006
    //   #7768/#7770/#7771, review #2016 #7812/#7813; `spec_models::host_lease` rule
    //   `skip_unfinished_take`), and protect their ancestors too. A freeze a sweep of this build
    //   left names that sweep in `open_host`, and so is TimedOut.
    // - Identify active layout-46 checkpoints for new-key migration (review #2006 #7772).
    let live_candidates: Vec<CellId> = snaps
        .iter()
        .filter_map(|(&cell, snap)| {
            let live = !snap.record.deleted() && !snap.record.shredded && snap.record.epoch > 0;
            let skipped = states.get(&cell).is_some_and(CellState::is_skipped);
            (live && !skipped).then_some(cell)
        })
        .collect();
    let newest_results: Vec<(CellId, Result<states::Newest, Error>)> = stream::iter(
        live_candidates,
    )
    .map(|cell| {
        let snap = &snaps[&cell];
        async move { (cell, states::newest(bucket, cell, (&snap.version, &snap.record)).await) }
    })
    .buffer_unordered(options.at_once.max(1))
    .collect()
    .await;
    let mut active_checkpoints: HashMap<CellId, (u64, u64)> = HashMap::new();
    let mut head_failed: Vec<Left> = Vec::new();
    let mut unverified_cells: BTreeSet<CellId> = BTreeSet::new();
    for (cell, res) in newest_results {
        let snap = &snaps[&cell];
        match res {
            Ok(states::Newest::Taken) => {
                states.insert(
                    cell,
                    CellState::SkipOpen("head changed concurrently during online sweep".to_owned()),
                );
            }
            Err(err) => {
                // Keep transient bucket read errors in `failed` rather than permanent `blocked`,
                // and protect transitive ancestors since we could not rule out an in-flight take.
                unverified_cells.insert(cell);
                let left = Left { key: snap.key.clone(), why: err.to_string() };
                if is_permanent_blocker(&err) {
                    head_blocked.push(left);
                } else {
                    head_failed.push(left);
                }
            }
            Ok(states::Newest::Found(newest)) => {
                if let Some(ckpt) = newest.as_ref().and_then(|s| s.checkpoint) {
                    active_checkpoints.insert(cell, ckpt);
                }
                let is_mid_take = match Head::joined(cell, snap.record.clone(), newest) {
                    Ok(Joined::Head(h)) => h.mid_take(),
                    _ => true,
                };
                if is_mid_take && !matches!(states.get(&cell), Some(CellState::TimedOut)) {
                    let why = match snap.record.open_host {
                        Some(host) => {
                            format!("cell is mid-take by live host {}", base32_id::Short(host))
                        }
                        None => "cell is mid-take, and its head does not say by whom (a take or \
                                 hand-over in progress, or what an older sweep-storage left when it \
                                 was stopped): if it stays so, open the cell for writing once, \
                                 close it, and sweep again"
                            .to_owned(),
                    };
                    states.insert(cell, CellState::SkipOpen(why));
                }
            }
        }
    }
    head_blocked.sort_by(|a, b| a.key.cmp(&b.key));
    head_failed.sort_by(|a, b| a.key.cmp(&b.key));

    // Transitive ancestor protection (`spec_models::host_lease` rule `skip_ancestors_of_open`):
    // also protect ancestors of cells whose `states::newest` could not be inspected.
    let open_seeds: Vec<CellId> = states
        .iter()
        .filter_map(|(&cell, st)| matches!(st, CellState::SkipOpen(_)).then_some(cell))
        .chain(unverified_cells.iter().copied())
        .collect();
    for seed in open_seeds {
        let mut cursor = seed;
        let mut visited = BTreeSet::from([seed]);
        while let Some(origin) = snaps.get(&cursor).and_then(|s| s.record.made.origin()) {
            let parent = origin.parent;
            if !visited.insert(parent) {
                break;
            }
            if !states.get(&parent).is_some_and(CellState::is_skipped) {
                states.insert(
                    parent,
                    CellState::SkipAncestor(format!("ancestor of open cell {seed}")),
                );
            }
            cursor = parent;
        }
    }

    let skipped_cells: BTreeSet<CellId> =
        states.iter().filter_map(|(&cell, st)| st.is_skipped().then_some(cell)).collect();
    let mut report = Report {
        unknown: listed
            .iter()
            .map(|m| m.key.as_str())
            .filter(|k| form(k) == Form::Unknown)
            .map(str::to_owned)
            .collect(),
        blocked: head_blocked,
        failed: head_failed,
        ..Report::default()
    };
    for (&cell, st) in &states {
        match st {
            CellState::SkipOpen(why) => {
                sweep_probe(options.emit_falsim_probes, "sweep_online_skip_open");
                report.skipped.push(Left { key: layout::head(cell), why: why.clone() });
            }
            CellState::SkipAncestor(why) => {
                sweep_probe(options.emit_falsim_probes, "sweep_online_skip_ancestor");
                report.skipped.push(Left { key: layout::head(cell), why: why.clone() });
            }
            _ => {}
        }
    }
    report.skipped.sort_by(|a, b| a.key.cmp(&b.key));

    // All decoded records (for `heirs` key inheritance even when a fork is skipped).
    let all_records: HashMap<CellId, Record> =
        snaps.iter().map(|(&c, s)| (c, s.record.clone())).collect();

    // Candidate keys: exclude any object owned by a skipped cell or a head-blocked/failed cell.
    let blocked_head_cells: BTreeSet<CellId> = report
        .blocked
        .iter()
        .chain(report.failed.iter())
        .filter_map(|left| layout::owner(&left.key))
        .collect();
    let eligible = |key: &str| {
        layout::owner(key).is_none_or(|cell| {
            !skipped_cells.contains(&cell) && !blocked_head_cells.contains(&cell)
        })
    };

    // Dry-run validate all candidate non-head plain objects and framed objects before writing.
    let mut would = Report::default();
    let candidate_plain = listed.iter().map(|m| m.key.as_str()).filter(|k| {
        form(k) == Form::Plain && !matches!(layout::kind(k), Kind::Head { .. }) && eligible(k)
    });
    convert_all_plain(bucket, candidate_plain.clone(), FROM_14, false, true, options, &mut would)
        .await;

    let candidate_framed =
        listed.iter().map(|m| m.key.as_str()).filter(|k| form(k) == Form::Framed && eligible(k));
    // Lazy KMS slot caching Result so a failed KMS init never panics when consulted by a second
    // cell (review #2006 #7773).
    let mut kms_init: Option<K> = Some(kms);
    let mut kms_cached: Option<Result<Arc<CachingKms>, String>> = None;
    let get_kms =
        async |kms_init: &mut Option<K>,
               kms_cached: &mut Option<Result<Arc<CachingKms>, String>>| {
            if let Some(cached) = kms_cached.as_ref() {
                return cached.clone().map_err(Error::Read);
            }
            let init = kms_init.take().expect("kms initialized once");
            let res = match named(bucket, FROM_14).await {
                Ok(named) => init(named).await,
                Err(err) => Err(err),
            };
            match res {
                Ok(kms) => {
                    *kms_cached = Some(Ok(Arc::clone(&kms)));
                    Ok(kms)
                }
                Err(err) => {
                    *kms_cached = Some(Err(err.to_string()));
                    Err(err)
                }
            }
        };
    let mut framed_plan = {
        let kms_fn = async || get_kms(&mut kms_init, &mut kms_cached).await;
        reframing(
            bucket,
            kms_fn,
            candidate_framed.clone(),
            &all_records,
            FROM_14,
            true,
            options,
            &mut would,
        )
        .await?
    };
    let already_bad: BTreeSet<CellId> = would
        .blocked
        .iter()
        .chain(would.failed.iter())
        .filter_map(|left| layout::owner(&left.key))
        .collect();
    framed_plan.retain(|cell, _| !already_bad.contains(cell));
    convert_all_framed(bucket, &framed_plan, FROM_14, false, true, options, &mut would).await;

    // Any cell with a corrupt/unreadable object, missing key, or transient dry-run read error
    // is left untouched while healthy closed cells still proceed; keep transient `failed` items
    // separate from permanent `blocked` items.
    let mut bad_cells: BTreeSet<CellId> = BTreeSet::new();
    for left in would.blocked.drain(..) {
        if let Some(cell) = layout::owner(&left.key) {
            bad_cells.insert(cell);
        }
        report.blocked.push(left);
    }
    for left in would.failed.drain(..) {
        if let Some(cell) = layout::owner(&left.key) {
            bad_cells.insert(cell);
        }
        report.failed.push(left);
    }
    report.blocked.sort_by(|a, b| a.key.cmp(&b.key));
    report.failed.sort_by(|a, b| a.key.cmp(&b.key));

    // Active layout-46 checkpoints that must be migrated to a brand-new key under a bumped epoch
    // rather than overwritten in place (review #2006 #7772).
    let active_old_checkpoints: BTreeSet<CellId> = active_checkpoints
        .iter()
        .filter_map(|(&cell, &(seg, ep))| {
            let key = layout::checkpoint(cell, seg, ep);
            framed_plan
                .get(&cell)
                .is_some_and(|r| r.objects.iter().any(|(k, _)| *k == key))
                .then_some(cell)
        })
        .collect();

    // Count heads/states that would convert in dry-run.
    if options.dry_run {
        for (&cell, snap) in &snaps {
            if skipped_cells.contains(&cell)
                || blocked_head_cells.contains(&cell)
                || bad_cells.contains(&cell)
            {
                continue;
            }
            if snap.format == FROM_14.current
                || snap.record.open_host.is_some()
                || active_old_checkpoints.contains(&cell)
            {
                *report.converted.entry("head").or_default() += 1;
            } else {
                report.already += 1;
            }
        }
        for (k, v) in would.converted {
            *report.converted.entry(k).or_default() += v;
        }
        report.already += would.already;
        return Ok(report);
    }

    // Track cells whose `<C>head` CAS or freeze raced/failed so Step 5B does not convert their
    // non-head objects, and the old active checkpoints that step 5A migrated and deleted.
    let mut raced_cells: BTreeSet<CellId> = BTreeSet::new();
    let mut superseded: BTreeSet<String> = BTreeSet::new();

    // Step 5A: For each healthy candidate cell, CAS `<C>head` FIRST using the exact `snap.version`
    // from Step 1 (`spec_models::host_lease` rules `cas_head_on_snapshot_ver` &
    // `freeze_epoch_on_timeout`).
    let mut cell_ids: Vec<CellId> = snaps
        .keys()
        .copied()
        .filter(|c| {
            !skipped_cells.contains(c) && !blocked_head_cells.contains(c) && !bad_cells.contains(c)
        })
        .collect();
    cell_ids.sort_unstable();

    for cell in cell_ids {
        let snap = &snaps[&cell];
        let st = states.get(&cell).cloned().unwrap_or(CellState::Closed);

        let live_persistent =
            !snap.record.deleted() && !snap.record.shredded && snap.record.epoch > 0;
        let has_old_active_ckpt = active_old_checkpoints.contains(&cell);
        // Bump epoch + freeze on:
        // - timed-out hosts (fences crashed/partitioned writer),
        // - live layout-46 heads (fences delayed pre-ratchet layout-46 PUTs; review #2006 #7769),
        // - live cells with an active layout-46 checkpoint (migrates active checkpoint to a new
        //   immutable key rather than overwriting in place; review #2006 #7772).
        let needs_freeze = live_persistent
            && (matches!(st, CellState::TimedOut)
                || snap.format == FROM_14.current
                || has_old_active_ckpt);
        let needs_head_write = needs_freeze
            || snap.format == FROM_14.current
            || snap.record.open_host.is_some()
            || matches!(st, CellState::ConfirmedClosed);
        if !needs_head_write {
            report.already += 1;
            continue;
        }

        // Enforce decoder bounds before issuing CAS (`Record::decode` rejects `swaps == u64::MAX`
        // and `epoch == Head::FINAL - 1`; review #2006 #7774).
        let Some(swaps) = snap.record.swaps.checked_add(1).filter(|&s| s < u64::MAX) else {
            report
                .failed
                .push(Left { key: snap.key.clone(), why: "head swaps exhausted".to_owned() });
            raced_cells.insert(cell);
            continue;
        };

        if needs_freeze {
            // A claim's `open_host` is cleared by one more write: never claimed without room for it.
            if swaps.checked_add(1).is_none_or(|cleared| cleared == u64::MAX) {
                report
                    .failed
                    .push(Left { key: snap.key.clone(), why: "head swaps exhausted".to_owned() });
                raced_cells.insert(cell);
                continue;
            }
            let Some(new_epoch) = snap.record.epoch.checked_add(1).filter(|&e| e < Head::FINAL - 1)
            else {
                report
                    .failed
                    .push(Left { key: snap.key.clone(), why: "head epoch exhausted".to_owned() });
                raced_cells.insert(cell);
                continue;
            };
            let kms = match get_kms(&mut kms_init, &mut kms_cached).await {
                Ok(k) => k,
                Err(err) => {
                    report.failed.push(Left { key: snap.key.clone(), why: err.to_string() });
                    raced_cells.insert(cell);
                    continue;
                }
            };
            let ring = match cell_ring(bucket, &kms, cell, &snap.record).await {
                Ok(r) => r,
                Err(err) => {
                    let left = Left {
                        key: snap.key.clone(),
                        why: format!("cannot unwrap cell keys to freeze cell: {err}"),
                    };
                    if is_permanent_blocker(&err) {
                        report.blocked.push(left);
                    } else {
                        report.failed.push(left);
                    }
                    raced_cells.insert(cell);
                    continue;
                }
            };
            let new_holder = bucket.random_u64() | 1;
            // Always preserve `copy: snap.record.copy` so a daemon restarted in the same pod
            // (or a handover/unattended directory holding un-uploaded commits) still sees its
            // directory named by `<C>head` instead of discarding local commits (review #2016
            // #7812).
            let frozen_record = Record {
                format: layout::FORMAT.current,
                epoch: new_epoch,
                holder: new_holder,
                swaps,
                open_host: Some(sweep_id),
                ..snap.record.clone()
            };
            let bytes = match frozen_record.encode_for_storage(CURRENT_STORAGE) {
                Ok((_, b)) => b,
                Err(err) => {
                    report.failed.push(Left { key: snap.key.clone(), why: err.to_string() });
                    raced_cells.insert(cell);
                    continue;
                }
            };
            match bucket::update(bucket, &snap.key, bytes, &snap.version).await? {
                Updated::Changed => {
                    sweep_probe(options.emit_falsim_probes, "sweep_online_conflict_skipped");
                    raced_cells.insert(cell);
                    report.skipped.push(Left {
                        key: snap.key.clone(),
                        why: "head changed concurrently during online sweep".to_owned(),
                    });
                    continue;
                }
                Updated::Updated(new_version) => {
                    let Joined::Head(claimed_head) =
                        Head::joined(cell, frozen_record.clone(), None)?
                    else {
                        raced_cells.insert(cell);
                        continue;
                    };
                    let claimed = head::Held::from_written(claimed_head, new_version);
                    match finish_freeze(
                        bucket,
                        cell,
                        &snap.key,
                        &claimed,
                        &ring,
                        &framed_plan,
                        &mut superseded,
                        &mut report,
                    )
                    .await?
                    {
                        FreezeOutcome::Done => {
                            if matches!(st, CellState::TimedOut) {
                                sweep_probe(
                                    options.emit_falsim_probes,
                                    "sweep_online_freeze_timed_out",
                                );
                            }
                            sweep_probe(options.emit_falsim_probes, "sweep_online_cell_converted");
                            *report.converted.entry("head").or_default() += 1;
                        }
                        FreezeOutcome::Raced | FreezeOutcome::Failed => {
                            raced_cells.insert(cell);
                        }
                    }
                }
            }
        } else {
            let next_record = Record {
                format: layout::FORMAT.current,
                swaps,
                open_host: None,
                ..snap.record.clone()
            };
            let bytes = match next_record.encode_for_storage(CURRENT_STORAGE) {
                Ok((_, b)) => b,
                Err(err) => {
                    report.failed.push(Left { key: snap.key.clone(), why: err.to_string() });
                    raced_cells.insert(cell);
                    continue;
                }
            };
            match bucket::update(bucket, &snap.key, bytes, &snap.version).await? {
                Updated::Updated(_) => {
                    sweep_probe(options.emit_falsim_probes, "sweep_online_cell_converted");
                    *report.converted.entry("head").or_default() += 1;
                }
                Updated::Changed => {
                    sweep_probe(options.emit_falsim_probes, "sweep_online_conflict_skipped");
                    raced_cells.insert(cell);
                    report.skipped.push(Left {
                        key: snap.key.clone(),
                        why: "head changed concurrently during online sweep".to_owned(),
                    });
                }
            }
        }
    }

    // Step 5B: Convert remaining non-head plain objects (reusing `eligible` so `blocked_head_cells`
    // are strictly excluded; review #2006 #7779) and remaining framed objects (excluding active
    // checkpoints already migrated and deleted in Step 5A; review #2006 #7772).
    let ready = |key: &str| {
        eligible(key)
            && layout::owner(key)
                .is_none_or(|cell| !bad_cells.contains(&cell) && !raced_cells.contains(&cell))
    };
    let ready_plain = listed.iter().map(|m| m.key.as_str()).filter(|k| {
        form(k) == Form::Plain && !matches!(layout::kind(k), Kind::Head { .. }) && ready(k)
    });
    convert_all_plain(bucket, ready_plain, FROM_14, true, true, options, &mut report).await;

    let ready_framed: BTreeMap<CellId, Reframing<'_>> = framed_plan
        .into_iter()
        .filter(|(cell, _)| !bad_cells.contains(cell) && !raced_cells.contains(cell))
        .map(|(cell, mut r)| {
            r.objects.retain(|(k, _)| !superseded.contains(*k));
            (cell, r)
        })
        .filter(|(_, r)| !r.objects.is_empty())
        .collect();
    let old_framed_count: usize = ready_framed.values().map(|of| of.objects.len()).sum();
    let total_ready_framed = listed
        .iter()
        .map(|m| m.key.as_str())
        .filter(|k| form(k) == Form::Framed && ready(k) && !superseded.contains(*k))
        .count();
    report.already += total_ready_framed.saturating_sub(old_framed_count) as u64;
    convert_all_framed(bucket, &ready_framed, FROM_14, true, true, options, &mut report).await;

    report.skipped.sort_by(|a, b| a.key.cmp(&b.key));
    report.blocked.sort_by(|a, b| a.key.cmp(&b.key));
    report.failed.sort_by(|a, b| a.key.cmp(&b.key));
    if !report.skipped.is_empty() || !report.blocked.is_empty() || !report.failed.is_empty() {
        return Ok(report);
    }

    // Step 6: Verify zero layout-46 objects remain across the bucket (concurrent layout-47 writes
    // by online hosts are permitted).
    let after_listed = bucket::list(bucket, "").await?;
    let mut remaining_46 = Vec::new();
    let check_keys: Vec<&str> = after_listed
        .iter()
        .map(|m| m.key.as_str())
        .filter(|k| matches!(form(k), Form::Plain | Form::Framed))
        .collect();
    let checked: Vec<(&str, Result<bool, Error>)> = stream::iter(check_keys)
        .map(|key| async move {
            let old = match form(key) {
                Form::Plain => match bucket::get(bucket, key).await? {
                    Some(obj) => is_old(version(&obj.bytes)?, FROM_14)?,
                    None => false,
                },
                Form::Framed => matches!(framed(bucket, key, FROM_14).await?, Framed::Old(_)),
                _ => false,
            };
            Ok::<_, Error>((key, Ok(old)))
        })
        .buffer_unordered(options.at_once.max(1))
        .try_collect()
        .await?;
    for (key, is_old_res) in checked {
        match is_old_res {
            Ok(true) => remaining_46.push(Left {
                key: key.to_owned(),
                why: "still at layout 46 after pass (run again)".to_owned(),
            }),
            Ok(false) => {}
            Err(err) => report.failed.push(Left { key: key.to_owned(), why: err.to_string() }),
        }
    }
    if !remaining_46.is_empty() || !report.failed.is_empty() {
        report.skipped.extend(remaining_46);
        report.skipped.sort_by(|a, b| a.key.cmp(&b.key));
        report.failed.sort_by(|a, b| a.key.cmp(&b.key));
        return Ok(report);
    }

    // Shrink `storage_versions` to `{CURRENT_STORAGE}` via conditional CAS, preserving any
    // unknown fields on `metadata.json`.
    loop {
        let Some(meta_obj) = bucket::get(bucket, layout::METADATA).await? else {
            return Err(Error::Read(format!("no {}: metadata disappeared", layout::METADATA)));
        };
        let meta = Metadata::decode(&meta_obj.bytes)?;
        if meta.storage != CURRENT_STORAGE {
            return Err(Error::Read(format!(
                "bucket storage changed to {} while sweeping",
                meta.storage
            )));
        }
        if meta.storage_versions.iter().all(|&v| v == CURRENT_STORAGE) {
            break;
        }
        let shrunk = Metadata { storage_versions: [CURRENT_STORAGE].into(), ..meta };
        match bucket::update(bucket, layout::METADATA, shrunk.encode()?, &meta_obj.meta.version)
            .await?
        {
            Updated::Updated(_) => break,
            Updated::Changed => continue,
        }
    }
    sweep_probe(options.emit_falsim_probes, "sweep_online_done");
    report.done = true;
    Ok(report)
}

/// What makes a bucket of this build's one of an earlier version, for tests of its converter.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    /// Turns `bucket` back into one at [`CONVERTED_STORAGE`] (storage 13, layout 45).
    pub async fn turn_back(bucket: &impl Bucket, kms: &Arc<CachingKms>) {
        let listed = bucket::list(bucket, "").await.unwrap();
        let (records, blocked) = records_13(bucket, &listed, Options::default()).await.unwrap();
        assert_eq!(blocked, [], "a bucket of this build's");
        let heirs = heirs(&records);
        let mut older = Vec::new();
        for Meta { key, .. } in listed {
            let object = bucket::get(bucket, &key).await.unwrap().unwrap();
            let bytes = match (form(&key), layout::kind(&key)) {
                (Form::Plain, Kind::Head { cell }) => {
                    layout::encode(&Record45::of(records[&cell].clone()))
                }
                (Form::Plain, _) => stamped(&object.bytes, FROM_13.current).unwrap(),
                (Form::Framed, _) => {
                    let owner = layout::owner(&key).unwrap();
                    let heirs = heirs.get(&owner).map_or(&[][..], Vec::as_slice);
                    let keys = held(bucket, kms, &records, heirs, owner).await;
                    reframed(&key, &object.bytes, &keys, layout::FORMAT, FROM_13.current).unwrap()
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
                format: FROM_13.current,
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
                wal_peer: record.wal_peer.as_ref().map(layout::v46::WalPeer::from_peer),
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
    use crate::testing::ratchet_at;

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
            let torn = [&FROM_13.current.to_le_bytes()[..], b"torn"].concat();
            bucket::create(&bucket, &key, torn).await.unwrap();
            assert_eq!(blocked().await, [key.as_str()]);
            bucket.delete(&key).await.unwrap();
        }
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

    /// Regression test (review #2037 #7960): when dry-run GETs succeed but a conditional PUT of
    /// one layout-45 segment is refused during the offline write phase, `convert()` must NOT
    /// publish `storage_versions = [15]` or return `done = true`.
    #[tokio::test]
    async fn offline_sweep_refused_segment_put_does_not_mark_done() {
        struct RefuseOnePut {
            inner: ObjectBucket,
            refuse_key: String,
        }
        impl Bucket for RefuseOnePut {
            fn get(
                &self,
                key: &str,
            ) -> impl Future<Output = Result<bucket::Object, bucket::Error>> + Send {
                self.inner.get(key)
            }
            fn get_range(
                &self,
                key: &str,
                range: bucket::ByteRange,
            ) -> impl Future<Output = Result<Vec<u8>, bucket::Error>> + Send {
                self.inner.get_range(key, range)
            }
            fn head(&self, key: &str) -> impl Future<Output = Result<Meta, bucket::Error>> + Send {
                self.inner.head(key)
            }
            fn list(
                &self,
                prefix: &str,
            ) -> impl Future<Output = Result<Vec<Meta>, bucket::Error>> + Send {
                self.inner.list(prefix)
            }
            fn list_delimited(
                &self,
                prefix: &str,
                page: bucket::Page<'_>,
            ) -> impl Future<Output = Result<bucket::Listing, bucket::Error>> + Send {
                self.inner.list_delimited(prefix, page)
            }
            fn put(
                &self,
                key: &str,
                bytes: bytes::Bytes,
                mode: bucket::PutMode,
            ) -> impl Future<Output = Result<Version, bucket::Error>> + Send {
                let refused = key == self.refuse_key && matches!(mode, bucket::PutMode::Update(_));
                let inner = &self.inner;
                async move {
                    if refused {
                        return Err(bucket::Error::Refused(bucket::Refusal::Denied));
                    }
                    inner.put(key, bytes, mode).await
                }
            }
            fn delete(&self, key: &str) -> impl Future<Output = Result<(), bucket::Error>> + Send {
                self.inner.delete(key)
            }
            fn now(&self) -> u64 {
                self.inner.now()
            }
            fn stopping(&self) -> impl Future<Output = ()> + Send {
                self.inner.stopping()
            }
            fn ratchet(&self) -> &formats::Ratchet {
                self.inner.ratchet()
            }
            fn ratchet_shared(&self) -> Arc<formats::Ratchet> {
                self.inner.ratchet_shared()
            }
        }

        let inner = ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "");
        let master = Arc::new(extent_keys::testing::MemoryKms::new());
        let kms = CachingKms::new(master.clone());
        let dek = Secret::from_bytes(&[7u8; 32]);
        let key_id = KeyId { cell: CELL.id, generation: FIRST };
        let (kek, wrapped) = kms.new_kek(CELL).await.unwrap();
        let own = keys::wrap_dek((&kek, FIRST), CELL, FIRST, &dek);
        let head = Head {
            keks: vec![Kek { generation: FIRST, wrapped }],
            deks: vec![own],
            ..Head::default()
        };
        let seg_key = layout::segment(CELL, 1, 1);
        let footer = layout::Footer {
            cell: CELL,
            segment: 1,
            epoch: 1,
            contents: layout::Contents::default(),
        };
        let footer = layout::encode_segment_footer(&footer);
        let framed = extent_frame::framed(b"data", &footer, (&dek, key_id));
        bucket::create(&inner, layout::METADATA, Metadata::at(CURRENT_STORAGE).encode().unwrap())
            .await
            .unwrap();
        bucket::create(&inner, &layout::head(CELL), Record::of(&head).encode().unwrap())
            .await
            .unwrap();
        bucket::create(&inner, &seg_key, framed).await.unwrap();
        testing::turn_back(&inner, &kms).await;

        let bucket = RefuseOnePut { inner, refuse_key: seg_key.clone() };
        let kms_fn = async |_| Ok(CachingKms::new(master.clone()));
        let report = convert(&bucket, kms_fn, Options::default()).await.unwrap();
        assert!(!report.done, "must not mark done when segment PUT was refused: {report:?}");
        assert!(
            report.failed.iter().any(|l| l.key == seg_key),
            "refused segment PUT must be recorded in report.failed: {report:?}"
        );
        let meta = Metadata::decode(
            &bucket::get(&bucket.inner, layout::METADATA).await.unwrap().unwrap().bytes,
        )
        .unwrap();
        assert_eq!(meta.storage, CONVERTED_STORAGE, "metadata must stay at storage 13");
    }

    /// Online sweep on a ratcheted storage-15 bucket (`storage_versions: [14, 15]`):
    /// - Converts cleanly closed layout-46 cells with zero pings.
    /// - Skips a cell open on a live host (verified via ping/pong) AND its layout-46 parent
    ///   (ancestor protection), leaving `done: false` and `storage_versions: [14, 15]`.
    /// - Reclaims a cell orphaned by a crashed host (lease timeout -> freezes epoch + clears
    ///   `open_host`).
    /// - Once the live host closes its cell, the next pass converts the remaining cells and
    ///   shrinks `storage_versions` to `[15]` (`done: true`).
    #[tokio::test]
    async fn online_sweep_skips_open_cells_and_ancestors_and_reclaims_crashed_host() {
        let bucket = Arc::new(
            ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "")
                .with_ratchet(ratchet_at(CURRENT_STORAGE)),
        );
        let master = Arc::new(extent_keys::testing::MemoryKms::new());
        let kms = CachingKms::new(master.clone());

        // Bucket ratcheted from 14 -> 15 (`storage_versions: [14, 15]`).
        let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
        bucket::create(&*bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();

        let closed_cell = CellId { tenant: 1, id: 10 };
        let parent_cell = CellId { tenant: 1, id: 20 };
        let open_child = CellId { tenant: 1, id: 21 };
        let crashed_cell = CellId { tenant: 1, id: 30 };

        let live_host: u64 = 0x1111_0001;
        let dead_host: u64 = 0x2222_0001;

        let make_head =
            |cell: CellId, made: crate::record::Made, storage: u32, open_host: Option<u64>| {
                let bucket = Arc::clone(&bucket);
                let kms = Arc::clone(&kms);
                async move {
                    let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                    let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                    let head = Head {
                        owner: cell.id,
                        made,
                        kind: Some(crate::cell::Kind::Disk),
                        keks: vec![Kek { generation: FIRST, wrapped }],
                        deks: vec![dek],
                        epoch: 1,
                        holder: 1,
                        token: 1,
                        opened: Some(1),
                        open_host,
                        ..Head::default()
                    };
                    let (_, bytes) = Record::of(&head).encode_for_storage(storage).unwrap();
                    bucket::create(&*bucket, &layout::head(cell), bytes).await.unwrap();
                    let (_, st_bytes) =
                        EpochState::of(&head, 1, 0).encode_for_storage(storage).unwrap();
                    bucket::create(&*bucket, &layout::state(cell, 1, 0), st_bytes).await.unwrap();
                }
            };

        // closed_cell and parent_cell are layout-46 (storage 14); open_child is layout-47 open on
        // live_host; crashed_cell is layout-47 orphaned by dead_host.
        make_head(closed_cell, crate::record::Made::Root, 14, None).await;
        make_head(parent_cell, crate::record::Made::Root, 14, None).await;
        make_head(
            open_child,
            crate::record::Made::Clone(layout::Origin { parent: parent_cell, at: 0, epoch: 1 }),
            15,
            Some(live_host),
        )
        .await;
        make_head(crashed_cell, crate::record::Made::Root, 15, Some(dead_host)).await;

        // Background poller answering for `live_host` (holding `open_child` open).
        let poller_bucket = Arc::clone(&bucket);
        let open_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let open_flag_task = Arc::clone(&open_flag);
        let poller_task = tokio::spawn(async move {
            let mut poller = host_lease::Poller::new(live_host);
            for _ in 0..80 {
                let open = if open_flag_task.load(std::sync::atomic::Ordering::Acquire) {
                    vec![host_lease::OpenCellEntry { cell: open_child, epoch: 1 }]
                } else {
                    vec![]
                };
                let _ = poller.poll_once(&*poller_bucket, || open).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let fast_opts = Options {
            dry_run: false,
            at_once: 4,
            lease_wait: Duration::from_millis(60),
            lease_poll: Duration::from_millis(5),
            ratchet_settle: Duration::ZERO,
            emit_falsim_probes: false,
        };
        let report1 = convert(&*bucket, async |_| Ok(CachingKms::new(master.clone())), fast_opts)
            .await
            .unwrap();

        assert!(!report1.done, "{report1:?}");
        // open_child and its ancestor parent_cell were skipped.
        let skipped_keys: BTreeSet<&str> = report1.skipped.iter().map(|l| l.key.as_str()).collect();
        assert!(skipped_keys.contains(layout::head(open_child).as_str()), "{report1:?}");
        assert!(skipped_keys.contains(layout::head(parent_cell).as_str()), "{report1:?}");
        // closed_cell was converted from layout 46 -> 47.
        let closed_bytes =
            bucket::get(&*bucket, &layout::head(closed_cell)).await.unwrap().unwrap().bytes;
        assert_eq!(version(&closed_bytes).unwrap(), 47);
        // parent_cell stayed untouched at layout 46 because open_child is open!
        let parent_bytes =
            bucket::get(&*bucket, &layout::head(parent_cell)).await.unwrap().unwrap().bytes;
        assert_eq!(version(&parent_bytes).unwrap(), 46);
        // crashed_cell was reclaimed after dead_host timed out: epoch bumped to 2, open_host = None,
        // and EpochState(2, 0) created freezing epoch 1.
        let crashed_rec = Record::decode(
            crashed_cell,
            &bucket::get(&*bucket, &layout::head(crashed_cell)).await.unwrap().unwrap().bytes,
        )
        .unwrap();
        assert_eq!(crashed_rec.epoch, 2);
        assert_eq!(crashed_rec.open_host, None);
        assert!(bucket::get(&*bucket, &layout::state(crashed_cell, 2, 0)).await.unwrap().is_some());

        // Now live_host closes open_child (simulating stale `open_host` after transient close fail:
        // live_host answers `pong` with empty open set -> confirmed closed -> converted!).
        open_flag.store(false, std::sync::atomic::Ordering::Release);
        let report2 = convert(&*bucket, async |_| Ok(CachingKms::new(master.clone())), fast_opts)
            .await
            .unwrap();
        assert!(report2.done, "{report2:?}");
        assert!(report2.skipped.is_empty(), "{report2:?}");
        let parent_bytes =
            bucket::get(&*bucket, &layout::head(parent_cell)).await.unwrap().unwrap().bytes;
        assert_eq!(version(&parent_bytes).unwrap(), 47);
        let child_rec = Record::decode(
            open_child,
            &bucket::get(&*bucket, &layout::head(open_child)).await.unwrap().unwrap().bytes,
        )
        .unwrap();
        assert_eq!(child_rec.open_host, None);
        let final_meta = crate::gates::metadata(&*bucket).await.unwrap().unwrap();
        assert_eq!(final_meta.storage_versions, BTreeSet::from([CURRENT_STORAGE]));

        poller_task.abort();
    }

    /// Mixed-version storage 14 <-> 15 readability & rollback boundary test (AGENTS.md):
    /// - Under storage 14, `Record::encode_for_storage(14)` writes layout 46 without `open_host`
    ///   and decodes cleanly via both v46 and current decoders.
    /// - Under storage 15, `Record::encode_for_storage(15)` writes layout 47 carrying `open_host`
    ///   and rejects invalid `open_host` combinations on decode.
    /// - A bucket holding both storage 14 and 15 objects reads both seamlessly even if `storage`
    ///   is rolled back to 14 while `storage_versions` retains `{14, 15}`.
    #[tokio::test]
    async fn storage_14_and_15_mixed_readability_and_rollback() {
        use crate::keys::{CachingKms, FIRST, Kek};
        use crate::layout::{EpochState, Head};
        use crate::metadata::Metadata;
        use crate::object_bucket::ObjectBucket;
        use extent_keys::Secret;

        let objects = Arc::new(object_store::memory::InMemory::new());
        let bucket14 = Arc::new(
            ObjectBucket::new(objects.clone(), "mixed-14-15")
                .with_ratchet(ratchet_at(OLDEST_WRITABLE_STORAGE)),
        );
        let bucket = Arc::new(
            ObjectBucket::new(objects.clone(), "mixed-14-15")
                .with_ratchet(ratchet_at(OLDEST_WRITABLE_STORAGE)),
        );
        let master = Arc::new(extent_keys::testing::MemoryKms::new());
        let kms = CachingKms::new(master);

        // Start bucket at storage 14.
        let meta14 = Metadata::at(OLDEST_WRITABLE_STORAGE);
        bucket::create(&*bucket, layout::METADATA, meta14.encode().unwrap()).await.unwrap();

        let cell14 = CellId { tenant: 0, id: 14 };
        let cell15 = CellId { tenant: 0, id: 15 };

        let make = |cell: CellId, open_host: Option<u64>| {
            let kms = kms.clone();
            async move {
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                Head {
                    owner: cell.id,
                    made: crate::record::Made::Root,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![dek],
                    epoch: 1,
                    holder: 1,
                    token: 1,
                    opened: Some(1),
                    open_host,
                    ..Head::default()
                }
            }
        };

        // Write cell14 at storage 14 (layout 46) — `open_host` is dropped on storage 14.
        let head14 = make(cell14, Some(0x1111)).await;
        let (fmt14, bytes14) = Record::of(&head14).encode_for_storage(14).unwrap();
        assert_eq!(fmt14, 46);
        let decoded14 = Record::decode(cell14, &bytes14).unwrap();
        assert_eq!(decoded14.format, 46);
        assert_eq!(decoded14.open_host, None);
        bucket::create(&*bucket, &layout::head(cell14), bytes14).await.unwrap();
        let (_, st14) = EpochState::of(&head14, 1, 0).encode_for_storage(14).unwrap();
        bucket::create(&*bucket, &layout::state(cell14, 1, 0), st14).await.unwrap();

        // Ratchet bucket to storage 15 (`storage_versions = {14, 15}`) and write cell15 at 15.
        crate::gates::ratchet(&*bucket, CURRENT_STORAGE).await.unwrap();
        bucket.ratchet().raise(CURRENT_STORAGE).unwrap();
        let head15 = make(cell15, Some(0x2222)).await;
        let (fmt15, bytes15) = Record::of(&head15).encode_for_storage(15).unwrap();
        assert_eq!(fmt15, 47);
        let decoded15 = Record::decode(cell15, &bytes15).unwrap();
        assert_eq!(decoded15.format, 47);
        assert_eq!(decoded15.open_host, Some(0x2222));
        bucket::create(&*bucket, &layout::head(cell15), bytes15).await.unwrap();
        let (_, st15) = EpochState::of(&head15, 1, 0).encode_for_storage(15).unwrap();
        bucket::create(&*bucket, &layout::state(cell15, 1, 0), st15).await.unwrap();

        // A reader pinned at storage 14 (simulating a rollback / mixed fleet) still reads both
        // layout-46 and layout-47 heads via `head::get`.
        let got14 = head::get(&*bucket14, cell14).await.unwrap().unwrap();
        assert_eq!(got14.open_host, None);
        let got15 = head::get(&*bucket14, cell15).await.unwrap().unwrap();
        assert_eq!(got15.open_host, Some(0x2222));
    }

    /// Regression tests for Review #2006 findings #7765, #7766, #7770, #7771, #7772, #7773,
    /// #7774, #7775, and #7779.
    #[tokio::test]
    async fn online_sweep_edge_cases_handover_resume_checkpoint_kms_bounds_truncated_blocked() {
        let make_bucket = || {
            let b = Arc::new(
                ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "")
                    .with_ratchet(ratchet_at(CURRENT_STORAGE)),
            );
            b
        };
        let fast_opts = Options {
            dry_run: false,
            at_once: 4,
            lease_wait: Duration::from_millis(60),
            lease_poll: Duration::from_millis(5),
            ratchet_settle: Duration::ZERO,
            emit_falsim_probes: false,
        };

        // 1. #7765 + #7766: storage-14 `head::birth` normalizes `open_host` to `None`, and
        // `head::set_open_host` with `Some(same_host)` advances `swaps` & ETag.
        {
            let b14 = Arc::new(
                ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "")
                    .with_ratchet(ratchet_at(OLDEST_WRITABLE_STORAGE)),
            );
            let master = Arc::new(extent_keys::testing::MemoryKms::new());
            let kms = CachingKms::new(master);
            let cell = CellId { tenant: 1, id: 101 };
            let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
            let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
            let planned = Head {
                owner: cell.id,
                made: crate::record::Made::Root,
                kind: Some(crate::cell::Kind::Disk),
                keks: vec![Kek { generation: FIRST, wrapped }],
                deks: vec![dek],
                epoch: 1,
                holder: 1,
                token: 1,
                opened: Some(1),
                open_host: Some(0xABCD),
                ..Head::default()
            };
            let born = head::birth(&*b14, cell, planned).await.unwrap();
            assert_eq!(born.head.format, 46);
            assert_eq!(born.head.open_host, None, "#7765: storage-14 birth must clear open_host");

            // Now on storage 15, calling `head::set_open_host` with the SAME `Some(host)` must
            // still advance `swaps` and ETag (#7766).
            b14.ratchet().raise(CURRENT_STORAGE).unwrap();
            let stamped = head::set_open_host(&*b14, cell, &born, Some(0xABCD)).await.unwrap();
            assert_eq!(stamped.head.open_host, Some(0xABCD));
            let reopened = head::set_open_host(&*b14, cell, &stamped, Some(0xABCD)).await.unwrap();
            assert_eq!(reopened.head.swaps, stamped.head.swaps + 1);
            assert_ne!(reopened.version(), stamped.version());
        }

        // 2. #7770 (handover mid-take skipped, `copy` preserved, parent skipped) +
        //    #7771 (interrupted synthetic freeze resumed instead of falsely marked done) +
        //    #7779 (blocked unreadable head leaves sibling layout-46 state untouched).
        {
            let bucket = make_bucket();
            let master = Arc::new(extent_keys::testing::MemoryKms::new());
            let kms = CachingKms::new(master.clone());
            let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
            bucket::create(&*bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();

            let parent = CellId { tenant: 1, id: 200 };
            let handover = CellId { tenant: 1, id: 201 };
            let interrupted = CellId { tenant: 1, id: 202 };
            let corrupt_cell = CellId { tenant: 1, id: 203 };

            for (cell, made, storage, epoch, copy, state_epoch) in [
                (parent, crate::record::Made::Root, 14u32, 1u64, None, Some(1u64)),
                // Layout-46 persistent handover: epoch 2 in head with `copy: Some(999)` and
                // newest state still at epoch 1 (`is_mid_take == true`).
                (
                    handover,
                    crate::record::Made::Clone(layout::Origin { parent, at: 0, epoch: 1 }),
                    14,
                    2,
                    Some(999),
                    Some(1),
                ),
                // Interrupted synthetic freeze: layout-47, `open_host: None`, `copy: None`,
                // epoch 2 in head with newest state at epoch 1 (`is_mid_take == true`).
                (interrupted, crate::record::Made::Root, 15, 2, None, Some(1)),
            ] {
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                let head = Head {
                    owner: cell.id,
                    made,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![dek],
                    epoch,
                    holder: 1,
                    token: 1,
                    opened: Some(1),
                    copy,
                    ..Head::default()
                };
                let (_, hbytes) = Record::of(&head).encode_for_storage(storage).unwrap();
                bucket::create(&*bucket, &layout::head(cell), hbytes).await.unwrap();
                if let Some(se) = state_epoch {
                    let (_, sbytes) =
                        EpochState::of(&head, se, 0).encode_for_storage(storage).unwrap();
                    bucket::create(&*bucket, &layout::state(cell, se, 0), sbytes).await.unwrap();
                }
            }

            // #7779: unreadable head + valid layout-46 state on `corrupt_cell`.
            bucket::create(&*bucket, &layout::head(corrupt_cell), b"not-a-valid-head".to_vec())
                .await
                .unwrap();
            let (_, corrupt_state) =
                EpochState::of(&Head::default(), 1, 0).encode_for_storage(14).unwrap();
            bucket::create(&*bucket, &layout::state(corrupt_cell, 1, 0), corrupt_state.clone())
                .await
                .unwrap();

            let report =
                convert(&*bucket, async |_| Ok(CachingKms::new(master.clone())), fast_opts)
                    .await
                    .unwrap();
            assert!(!report.done, "{report:?}");

            // #7770: handover & its parent were skipped, `copy == Some(999)` & epoch 2 intact.
            let ho_rec = Record::decode(
                handover,
                &bucket::get(&*bucket, &layout::head(handover)).await.unwrap().unwrap().bytes,
            )
            .unwrap();
            assert_eq!(ho_rec.format, 46);
            assert_eq!(ho_rec.epoch, 2);
            assert_eq!(ho_rec.copy, Some(999));
            let parent_bytes =
                bucket::get(&*bucket, &layout::head(parent)).await.unwrap().unwrap().bytes;
            assert_eq!(version(&parent_bytes).unwrap(), 46);

            // #7771 & #7813: mid-take cell with `copy == None` (either interrupted freeze or
            // live `cladefs_wasm` mid-take) is skipped without colliding on `EpochState(2, 0)` or
            // declaring `done: true`.
            assert!(
                bucket::get(&*bucket, &layout::state(interrupted, 2, 0)).await.unwrap().is_none(),
                "#7813: sweep must not collide by writing EpochState(2, 0) on a mid-take cell"
            );
            let skipped_keys: BTreeSet<&str> =
                report.skipped.iter().map(|l| l.key.as_str()).collect();
            assert!(
                skipped_keys.contains(layout::head(interrupted).as_str()),
                "#7771: mid-take cell must be skipped so sweep never reports done: {report:?}"
            );

            // #7779: sibling layout-46 state of unreadable head remained untouched at layout 46.
            let got_corrupt_state = bucket::get(&*bucket, &layout::state(corrupt_cell, 1, 0))
                .await
                .unwrap()
                .unwrap()
                .bytes;
            assert_eq!(
                version(&got_corrupt_state).unwrap(),
                46,
                "#7779: blocked head's state must not be rewritten"
            );
        }

        // 3. #7772: closed layout-47 head pointing to a layout-46 active checkpoint migrates it
        // to a brand-new key `layout::checkpoint(cell, seg, new_epoch)` and deletes the old key.
        {
            let bucket = make_bucket();
            let master = Arc::new(extent_keys::testing::MemoryKms::new());
            let kms = CachingKms::new(master.clone());
            let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
            bucket::create(&*bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();

            let cell = CellId { tenant: 1, id: 300 };
            let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
            let dek_secret = Secret::random();
            let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &dek_secret);
            let head = Head {
                owner: cell.id,
                made: crate::record::Made::Root,
                kind: Some(crate::cell::Kind::Disk),
                keks: vec![Kek { generation: FIRST, wrapped }],
                deks: vec![dek],
                epoch: 1,
                holder: 1,
                token: 1,
                end: 1,
                runs: vec![(0, 1)],
                opened: Some(1),
                checkpoint: Some((0, 1)),
                ..Head::default()
            };
            // Head & EpochState are already layout 47, while active checkpoint is layout 46!
            let (_, hbytes) = Record::of(&head).encode_for_storage(15).unwrap();
            bucket::create(&*bucket, &layout::head(cell), hbytes).await.unwrap();
            let (_, sbytes) = EpochState::of(&head, 1, 0).encode_for_storage(15).unwrap();
            bucket::create(&*bucket, &layout::state(cell, 1, 0), sbytes).await.unwrap();
            let state = State::new(cell);
            let key_id = KeyId { cell: cell.id, generation: FIRST };
            let (old_ckpt, _) = checkpoint::encode_kept_as(&state, (&dek_secret, key_id), 46);
            let old_ckpt_key = layout::checkpoint(cell, 0, 1);
            bucket::create(&*bucket, &old_ckpt_key, old_ckpt).await.unwrap();

            let report =
                convert(&*bucket, async |_| Ok(CachingKms::new(master.clone())), fast_opts)
                    .await
                    .unwrap();
            assert!(report.done, "{report:?}");
            // Head bumped to epoch 2, new checkpoint at epoch 2, old checkpoint deleted.
            let new_rec = Record::decode(
                cell,
                &bucket::get(&*bucket, &layout::head(cell)).await.unwrap().unwrap().bytes,
            )
            .unwrap();
            assert_eq!(new_rec.epoch, 2);
            let new_state = EpochState::decode(
                cell,
                2,
                0,
                &bucket::get(&*bucket, &layout::state(cell, 2, 0)).await.unwrap().unwrap().bytes,
            )
            .unwrap();
            assert_eq!(new_state.checkpoint, Some((0, 2)));
            let new_ckpt_bytes = bucket::get(&*bucket, &layout::checkpoint(cell, 0, 2))
                .await
                .unwrap()
                .expect("new-key checkpoint created")
                .bytes;
            let holds = HashMap::from([(key_id, dek_secret)]);
            assert_eq!(checkpoint::decode_under(&new_ckpt_bytes, &holds).unwrap(), state);
            assert!(
                bucket::get(&*bucket, &old_ckpt_key).await.unwrap().is_none(),
                "unreferenced old layout-46 checkpoint deleted"
            );
        }

        // 4. #7773 (failed lazy KMS on 2 timed-out cells does not panic) +
        //    #7774 (`swaps == u64::MAX - 1` and `epoch == Head::FINAL - 2` rejected pre-CAS).
        {
            let bucket = make_bucket();
            let master = Arc::new(extent_keys::testing::MemoryKms::new());
            let kms = CachingKms::new(master.clone());
            let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
            bucket::create(&*bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();

            for id in [401u64, 402] {
                let cell = CellId { tenant: 1, id };
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                let head = Head {
                    owner: cell.id,
                    made: crate::record::Made::Root,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![dek],
                    epoch: 1,
                    holder: 1,
                    token: 1,
                    opened: Some(1),
                    open_host: Some(0xDEAD_0001),
                    ..Head::default()
                };
                let (_, hbytes) = Record::of(&head).encode_for_storage(15).unwrap();
                bucket::create(&*bucket, &layout::head(cell), hbytes).await.unwrap();
                let (_, sbytes) = EpochState::of(&head, 1, 0).encode_for_storage(15).unwrap();
                bucket::create(&*bucket, &layout::state(cell, 1, 0), sbytes).await.unwrap();
            }
            let report = convert(
                &*bucket,
                async |_| Err(Error::Read("simulated KMS unavailable".into())),
                fast_opts,
            )
            .await
            .unwrap();
            assert!(!report.done);
            assert_eq!(report.failed.len(), 2, "#7773: both cells report KMS failure cleanly");

            // #7774: boundary `swaps == u64::MAX - 1` and `epoch == Head::FINAL - 2`.
            let b_bounds = make_bucket();
            bucket::create(&*b_bounds, layout::METADATA, meta.encode().unwrap()).await.unwrap();
            let max_swaps_cell = CellId { tenant: 1, id: 410 };
            let max_epoch_cell = CellId { tenant: 1, id: 411 };
            for (cell, swaps, epoch) in
                [(max_swaps_cell, u64::MAX - 1, 1), (max_epoch_cell, 0, Head::FINAL - 2)]
            {
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                let head = Head {
                    owner: cell.id,
                    made: crate::record::Made::Root,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![dek],
                    epoch,
                    holder: 1,
                    token: 1,
                    swaps,
                    opened: Some(1),
                    ..Head::default()
                };
                let (_, hbytes) = Record::of(&head).encode_for_storage(14).unwrap();
                bucket::create(&*b_bounds, &layout::head(cell), hbytes).await.unwrap();
                let (_, sbytes) = EpochState::of(&head, epoch, 0).encode_for_storage(14).unwrap();
                bucket::create(&*b_bounds, &layout::state(cell, epoch, 0), sbytes).await.unwrap();
            }
            let rep_bounds =
                convert(&*b_bounds, async |_| Ok(CachingKms::new(master.clone())), fast_opts)
                    .await
                    .unwrap();
            assert!(!rep_bounds.done);
            assert_eq!(rep_bounds.failed.len(), 2, "#7774: both boundary cells refused pre-CAS");
            // Both heads must still decode cleanly (were not overwritten with invalid counters).
            for cell in [max_swaps_cell, max_epoch_cell] {
                let raw =
                    bucket::get(&*b_bounds, &layout::head(cell)).await.unwrap().unwrap().bytes;
                Record::decode(cell, &raw).expect("boundary head stayed decodable");
            }
        }

        // 5. #7775: truncated pong from `host_a` skips only `host_a`'s cells, NOT unrelated closed
        // cells.
        {
            let bucket = make_bucket();
            let master = Arc::new(extent_keys::testing::MemoryKms::new());
            let kms = CachingKms::new(master.clone());
            let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
            bucket::create(&*bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();

            let host_a: u64 = 0x5555_0001;
            let cell_a = CellId { tenant: 1, id: 501 };
            let unrelated_closed = CellId { tenant: 1, id: 502 };
            for (cell, storage, open_host) in
                [(cell_a, 15u32, Some(host_a)), (unrelated_closed, 14, None)]
            {
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                let head = Head {
                    owner: cell.id,
                    made: crate::record::Made::Root,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![dek],
                    epoch: 1,
                    holder: 1,
                    token: 1,
                    opened: Some(1),
                    open_host,
                    ..Head::default()
                };
                let (_, hbytes) = Record::of(&head).encode_for_storage(storage).unwrap();
                bucket::create(&*bucket, &layout::head(cell), hbytes).await.unwrap();
                let (_, sbytes) = EpochState::of(&head, 1, 0).encode_for_storage(storage).unwrap();
                bucket::create(&*bucket, &layout::state(cell, 1, 0), sbytes).await.unwrap();
            }
            // Background poller for `host_a` answering with a TRUNCATED pong (> MAX_PONG_OPEN_CELLS).
            let pb = Arc::clone(&bucket);
            let poller_task = tokio::spawn(async move {
                let mut poller = host_lease::Poller::new(host_a);
                for _ in 0..80 {
                    let many: Vec<_> = (0..=host_lease::MAX_PONG_OPEN_CELLS)
                        .map(|i| host_lease::OpenCellEntry {
                            cell: CellId { tenant: 9, id: i as u64 + 1 },
                            epoch: 1,
                        })
                        .collect();
                    let _ = poller.poll_once(&*pb, || many).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            let report =
                convert(&*bucket, async |_| Ok(CachingKms::new(master.clone())), fast_opts)
                    .await
                    .unwrap();
            poller_task.abort();
            assert!(!report.done);
            // `cell_a` was skipped, while `unrelated_closed` WAS converted to layout 47!
            let skipped_keys: BTreeSet<&str> =
                report.skipped.iter().map(|l| l.key.as_str()).collect();
            assert!(skipped_keys.contains(layout::head(cell_a).as_str()));
            assert!(!skipped_keys.contains(layout::head(unrelated_closed).as_str()));
            let closed_bytes = bucket::get(&*bucket, &layout::head(unrelated_closed))
                .await
                .unwrap()
                .unwrap()
                .bytes;
            assert_eq!(version(&closed_bytes).unwrap(), 47);
        }

        // 6. #7812 (freeze preserves `copy` on timed-out cells) + #7816 (`ratchet_settle` skips
        //    layout-46 `open_host == None` heads until `metadata.json` ages past the grace period).
        {
            let bucket = make_bucket();
            let master = Arc::new(extent_keys::testing::MemoryKms::new());
            let kms = CachingKms::new(master.clone());
            let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
            bucket::create(&*bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();

            let timed_out_with_copy = CellId { tenant: 1, id: 601 };
            let fresh_v46 = CellId { tenant: 1, id: 602 };
            for (cell, storage, copy, open_host) in [
                (timed_out_with_copy, 15u32, Some(777u64), Some(0xDEAD_6001u64)),
                (fresh_v46, 14, Some(888), None),
            ] {
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let dek = keys::wrap_dek((&kek, FIRST), cell, FIRST, &Secret::random());
                let head = Head {
                    owner: cell.id,
                    made: crate::record::Made::Root,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![dek],
                    epoch: 1,
                    holder: 1,
                    token: 1,
                    opened: Some(1),
                    copy,
                    open_host,
                    ..Head::default()
                };
                let (_, hbytes) = Record::of(&head).encode_for_storage(storage).unwrap();
                bucket::create(&*bucket, &layout::head(cell), hbytes).await.unwrap();
                let (_, sbytes) = EpochState::of(&head, 1, 0).encode_for_storage(storage).unwrap();
                bucket::create(&*bucket, &layout::state(cell, 1, 0), sbytes).await.unwrap();
            }

            // With `ratchet_settle: 60s`, `fresh_v46` is skipped while `timed_out_with_copy` is
            // frozen with `copy == Some(777)` preserved.
            let settle_opts = Options { ratchet_settle: Duration::from_secs(60), ..fast_opts };
            let report =
                convert(&*bucket, async |_| Ok(CachingKms::new(master.clone())), settle_opts)
                    .await
                    .unwrap();
            assert!(!report.done, "{report:?}");
            let skipped_keys: BTreeSet<&str> =
                report.skipped.iter().map(|l| l.key.as_str()).collect();
            assert!(
                skipped_keys.contains(layout::head(fresh_v46).as_str()),
                "#7816: freshly ratcheted layout-46 head must be skipped during ratchet_settle"
            );
            let frozen_rec = Record::decode(
                timed_out_with_copy,
                &bucket::get(&*bucket, &layout::head(timed_out_with_copy))
                    .await
                    .unwrap()
                    .unwrap()
                    .bytes,
            )
            .unwrap();
            assert_eq!(frozen_rec.epoch, 2);
            assert_eq!(frozen_rec.open_host, None);
            assert_eq!(
                frozen_rec.copy,
                Some(777),
                "#7812: synthetic freeze must preserve copy identity"
            );
        }
    }
    /// What happens to a sweep at one of its writes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum At {
        /// It dies, the write never sent.
        KilledBefore,
        /// It dies, the write landed.
        KilledAfter,
        /// The bucket refuses the write, and the sweep goes on as it will.
        Refused,
        /// A second sweep runs to its end before the write lands.
        Overtaken,
        /// A host takes the closed cell before the write lands, and has it still after.
        Opened,
        /// A fork of the closed cell writes its reference before the write lands.
        Forked,
    }

    /// A bucket whose write number `stop`, of one sweep's, goes as `at` says.
    struct Stops {
        bucket: crate::testing::Direct,
        at: At,
        stop: usize,
        writes: std::sync::atomic::AtomicUsize,
        reached: tokio::sync::Notify,
        go_on: tokio::sync::Notify,
    }

    impl Stops {
        async fn write<T>(
            &self,
            write: impl FnOnce() -> Result<T, bucket::Error>,
        ) -> Result<T, bucket::Error> {
            let n = self.writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n != self.stop {
                return write();
            }
            match self.at {
                At::Refused => {
                    self.reached.notify_one();
                    Err(bucket::Error::Refused(bucket::Refusal::Denied))
                }
                At::KilledBefore | At::KilledAfter => {
                    if self.at == At::KilledAfter {
                        drop(write());
                    }
                    self.reached.notify_one();
                    std::future::pending().await
                }
                At::Overtaken | At::Opened | At::Forked => {
                    self.reached.notify_one();
                    self.go_on.notified().await;
                    write()
                }
            }
        }
    }

    impl Bucket for Stops {
        async fn get(&self, key: &str) -> Result<bucket::Object, bucket::Error> {
            self.bucket.get(key).await
        }
        async fn get_range(
            &self,
            key: &str,
            range: bucket::ByteRange,
        ) -> Result<Vec<u8>, bucket::Error> {
            self.bucket.get_range(key, range).await
        }
        async fn head(&self, key: &str) -> Result<Meta, bucket::Error> {
            self.bucket.head(key).await
        }
        async fn list(&self, prefix: &str) -> Result<Vec<Meta>, bucket::Error> {
            self.bucket.list(prefix).await
        }
        async fn list_delimited(
            &self,
            prefix: &str,
            page: bucket::Page<'_>,
        ) -> Result<bucket::Listing, bucket::Error> {
            self.bucket.list_delimited(prefix, page).await
        }
        async fn put(
            &self,
            key: &str,
            bytes: bytes::Bytes,
            mode: bucket::PutMode,
        ) -> Result<Version, bucket::Error> {
            self.write(|| self.bucket.0.put_now(key, bytes, mode)).await
        }
        async fn delete(&self, key: &str) -> Result<(), bucket::Error> {
            self.write(|| self.bucket.0.delete_now(key)).await
        }
        fn now(&self) -> u64 {
            self.bucket.now()
        }
        fn random_u64(&self) -> u64 {
            self.bucket.random_u64()
        }
        async fn stopping(&self) {
            std::future::pending().await
        }
        fn ratchet(&self) -> &formats::Ratchet {
            self.bucket.ratchet()
        }
        fn ratchet_shared(&self) -> Arc<formats::Ratchet> {
            self.bucket.ratchet_shared()
        }
    }

    const CLOSED: CellId = CellId { tenant: 1, id: 701 };
    const CRASHED: CellId = CellId { tenant: 1, id: 702 };
    const COPY: Option<u64> = Some(777);
    const QUICK: Options = Options {
        dry_run: false,
        at_once: 1,
        lease_wait: Duration::from_secs(45),
        lease_poll: Duration::from_secs(5),
        ratchet_settle: Duration::ZERO,
        emit_falsim_probes: false,
    };

    /// What `cell`'s checkpoint at its segment 0, its only one, holds.
    fn contents(cell: CellId) -> State {
        State { through: Some(0), ..State::new(cell) }
    }

    /// A bucket ratcheted to storage 15, in which a sweep has two cells to take, each with a layout-46
    /// checkpoint its state names: one of layout 46, closed, and one of layout 47 that a dead host
    /// left open.
    struct Unswept {
        bucket: crate::testing::Direct,
        kms: Arc<CachingKms>,
        deks: HashMap<CellId, HashMap<KeyId, Secret>>,
    }

    impl Unswept {
        async fn new() -> Self {
            let sim = crate::testing::SimBucket::new().with_ratchet(ratchet_at(CURRENT_STORAGE));
            let bucket = crate::testing::Direct(sim);
            let kms = CachingKms::new(Arc::new(extent_keys::testing::MemoryKms::new()));
            let meta = Metadata::at(OLDEST_WRITABLE_STORAGE).moved_to(CURRENT_STORAGE);
            bucket::create(&bucket, layout::METADATA, meta.encode().unwrap()).await.unwrap();
            let mut deks = HashMap::new();
            for (cell, storage, open_host) in [(CLOSED, 14, None), (CRASHED, 15, Some(0xDEAD_0001))]
            {
                let (kek, wrapped) = kms.new_kek(cell).await.unwrap();
                let secret = Secret::random();
                let head = Head {
                    owner: cell.id,
                    made: crate::record::Made::Root,
                    kind: Some(crate::cell::Kind::Disk),
                    keks: vec![Kek { generation: FIRST, wrapped }],
                    deks: vec![keys::wrap_dek((&kek, FIRST), cell, FIRST, &secret)],
                    epoch: 1,
                    holder: 1,
                    token: 1,
                    end: 1,
                    runs: vec![(0, 1)],
                    opened: Some(1),
                    checkpoint: Some((0, 1)),
                    copy: COPY,
                    open_host,
                    ..Head::default()
                };
                let (_, record) = Record::of(&head).encode_for_storage(storage).unwrap();
                bucket::create(&bucket, &layout::head(cell), record).await.unwrap();
                let (_, state) = EpochState::of(&head, 1, 0).encode_for_storage(storage).unwrap();
                bucket::create(&bucket, &layout::state(cell, 1, 0), state).await.unwrap();
                let id = KeyId { cell: cell.id, generation: FIRST };
                let (checkpoint, _) =
                    checkpoint::encode_kept_as(&contents(cell), (&secret, id), 46);
                let key = layout::checkpoint(cell, 0, 1);
                bucket::create(&bucket, &key, checkpoint).await.unwrap();
                deks.insert(cell, HashMap::from([(id, secret)]));
            }
            Self { bucket, kms, deks }
        }

        async fn sweep(&self, bucket: &impl Bucket) -> Result<Report, Error> {
            convert(bucket, async |_| Ok(self.kms.clone()), QUICK).await
        }

        async fn head(&self, cell: CellId) -> Head {
            head::get(&self.bucket, cell).await.unwrap().unwrap()
        }

        /// The checkpoint `cell`'s newest state names is there, and holds what the cell does.
        async fn assert_readable(&self, cell: CellId, when: &str) {
            let key = self.head(cell).await.checkpoint(cell).unwrap();
            let object = bucket::get(&self.bucket, &key).await.unwrap();
            let object = object.unwrap_or_else(|| panic!("{when}: {cell} names {key}, gone"));
            let state = checkpoint::decode_under(&object.bytes, &self.deks[&cell]);
            assert_eq!(state.unwrap(), contents(cell), "{when}");
        }

        /// Swept again, as operating.md says to, every cell is whole, and, if `collected`, the
        /// collector leaves nothing of what the sweeps left behind.
        async fn assert_finished(&self, when: &str, collected: bool) {
            let mut report = self.sweep(&self.bucket).await.unwrap();
            if !report.done {
                report = self.sweep(&self.bucket).await.unwrap();
            }
            assert!(report.done, "{when}: {report:?}");
            self.assert_whole(when).await;
            if !collected {
                return;
            }
            crate::testing::collect_until_quiet(&self.bucket).await.unwrap();
            for cell in [CLOSED, CRASHED] {
                self.assert_readable(cell, when).await;
                let kept = crate::testing::objects(&self.bucket, cell, "checkpoint").await;
                assert_eq!(kept.len(), 1, "{when}: {kept:?}");
            }
        }

        async fn assert_whole(&self, when: &str) {
            for cell in [CLOSED, CRASHED] {
                let head = self.head(cell).await;
                assert!(!head.mid_take(), "{when}: {head:?}");
                assert_eq!(
                    (head.format, head.open_host, head.copy),
                    (layout::FORMAT.current, None, COPY),
                    "{when}"
                );
                self.assert_readable(cell, when).await;
            }
        }

        /// Writes and counts the first state of a take of `cell`, as its taker does.
        async fn open(&self, cell: CellId, held: &head::Held) -> Result<(), Error> {
            let record = Record::of(&held.head);
            let ring = cell_ring(&self.bucket, &self.kms, cell, &record).await?;
            let frozen = states::freeze(&self.bucket, cell, held, &ring, false).await?;
            let state = EpochState::of(&frozen.head, record.epoch, 0);
            states::create(&self.bucket, cell, &state).await?;
            self.count(cell, held).await
        }

        async fn count(&self, cell: CellId, held: &head::Held) -> Result<(), Error> {
            let taking = (held.head.epoch, held.head.holder);
            states::count_by(&self.bucket, cell, taking, held.head.open_host).await
        }
    }

    /// A sweep stopped at any one of its writes, in any of the ways of [`At`], leaves every cell
    /// readable, fences no host that opened one meanwhile, and leaves nothing that the next sweep
    /// does not finish.
    #[tokio::test(start_paused = true)]
    async fn an_online_sweep_stopped_at_any_write_is_finished_by_the_next() {
        for at in
            [At::KilledBefore, At::KilledAfter, At::Refused, At::Overtaken, At::Opened, At::Forked]
        {
            let mut stop = 0;
            loop {
                let when = format!("{at:?} at write {stop}");
                let unswept = Unswept::new().await;
                let stops = Stops {
                    bucket: crate::testing::Direct(unswept.bucket.0.clone()),
                    at,
                    stop,
                    writes: 0.into(),
                    reached: tokio::sync::Notify::new(),
                    go_on: tokio::sync::Notify::new(),
                };
                let mut sweeping = Box::pin(unswept.sweep(&stops));
                let ended = tokio::select! {
                    biased;
                    () = stops.reached.notified() => None,
                    ended = &mut sweeping => Some(ended),
                };
                if let Some(Ok(report)) = &ended
                    && stops.writes.load(std::sync::atomic::Ordering::Relaxed) <= stop
                {
                    assert!(report.done, "{when}: {report:?}");
                    break;
                }
                let mut host = None;
                let first = match at {
                    At::KilledBefore | At::KilledAfter => {
                        drop(sweeping);
                        None
                    }
                    At::Refused => Some(match ended {
                        Some(ended) => ended,
                        None => sweeping.await,
                    }),
                    At::Overtaken => {
                        unswept.sweep(&unswept.bucket).await.unwrap();
                        stops.go_on.notify_one();
                        Some(sweeping.await)
                    }
                    At::Opened => {
                        let taking = head::Taking {
                            holder: 9,
                            token: 2,
                            copy: COPY,
                            open_host: Some(0xA11E),
                            ..head::Taking::default()
                        };
                        let found = head::read(&unswept.bucket, CLOSED).await.unwrap();
                        let held =
                            head::take(&unswept.bucket, CLOSED, found, &taking).await.unwrap();
                        unswept.open(CLOSED, &held).await.unwrap();
                        host = Some(held);
                        stops.go_on.notify_one();
                        Some(sweeping.await)
                    }
                    At::Forked => {
                        let taken = !unswept.head(CLOSED).await.mid_take()
                            && unswept.head(CLOSED).await.epoch > 1;
                        let fork = CellId { tenant: 1, id: 703 };
                        let reference = layout::Reference::of_format(7, layout::FORMAT.current);
                        let key = layout::reference(CLOSED, 0, fork);
                        bucket::create(&unswept.bucket, &key, layout::encode(&reference))
                            .await
                            .unwrap();
                        stops.go_on.notify_one();
                        let first = sweeping.await;
                        // Before the sweep's state, its fork may be of a version still named then.
                        let origin = layout::checkpoint(CLOSED, 0, 1);
                        let origin = bucket::get(&unswept.bucket, &origin).await.unwrap();
                        assert!(taken || origin.is_some(), "{when}: the fork's origin is gone");
                        Some(first)
                    }
                };
                if let Some(Ok(report)) = &first {
                    assert!(report.blocked.is_empty(), "{when}: {report:?}");
                }
                for cell in [CLOSED, CRASHED] {
                    unswept.assert_readable(cell, &when).await;
                }
                if let Some(held) = host {
                    // Its take stands, and its close finds the head as the take left it.
                    unswept.count(CLOSED, &held).await.expect(&when);
                    head::set_open_host(&unswept.bucket, CLOSED, &held, None).await.expect(&when);
                } else if let Some(Ok(Report { done: true, .. })) = first {
                    unswept.assert_whole(&when).await;
                }
                unswept.assert_finished(&when, at != At::Forked).await;
                stop += 1;
            }
            // At least the claim, checkpoint, state, deletion and clearing of each cell's take.
            assert!(stop >= 10, "{at:?}: a sweep of {stop} writes");
        }
    }

    /// A take that names no host, of a `cladefs_wasm` client's or of a hand-over whose target has not
    /// opened the cell yet, is left alone by every sweep however long it takes, though what it took
    /// over was a dead host's, and ends as it would have.
    #[tokio::test(start_paused = true)]
    async fn online_sweeps_leave_takes_that_name_no_host_alone() {
        for hand_over in [false, true] {
            let unswept = Unswept::new().await;
            let bucket = &unswept.bucket;
            let held = match hand_over {
                false => crate::testing::take(bucket, CRASHED, 9, 2).await.unwrap(),
                true => {
                    let offer = head::handover::Offer::of(&unswept.head(CRASHED).await).unwrap();
                    let target = head::handover::Target { host: 7, holder: 9, token: 2, copy: 888 };
                    head::handover::move_cell(bucket, CRASHED, &offer, target).await.unwrap()
                }
            };
            for _ in 0..3 {
                let report = unswept.sweep(bucket).await.unwrap();
                let key = layout::head(CRASHED);
                let why = report.skipped.iter().find(|left| left.key == key).map(|left| &left.why);
                assert!(why.is_some_and(|why| why.contains("does not say by whom")), "{report:?}");
                assert!(!report.done);
                tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            }
            unswept.open(CRASHED, &held).await.expect("the take stands");
            assert!(unswept.sweep(bucket).await.unwrap().done);
            unswept.assert_readable(CRASHED, "once its taker opened it").await;
            // Once open it reads as closed, its opener naming no host: with a layout-46 checkpoint to
            // convert still, the sweep fences that opener, as operating.md says.
            assert!(matches!(unswept.count(CRASHED, &held).await, Err(Error::Fenced)));
        }
    }
}
