// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a cell's head (doc-33): its taking record ([`layout::Record`]), written conditionally
//! (S3 If-Match, GCS generation, Azure ETag) only on a take's claim ([`take`]), deletion, shred,
//! key rotation, or a change of its WAL's backup peer. Every segment and per-epoch state
//! ([`layout::EpochState`]) is written once under `<C>e/<epoch>/`; a writer's writes count only
//! once a GET of the taking record after them still finds that writer's taking ([`crate::states`]).
//!
//! A taking is a host's placement of the cell and its writer's at once, one conditional write
//! ([`take`]): refused to a placement of a lower token than the one holding it ([`Error::Stale`]),
//! so that a placement cut off takes no cell back from the one after it (TASK-39.7). It gives the
//! cell what it lacks in the same write: a kind, a KEK, a DEK ([`Taking`]). Its writer then
//! freezes, recovers, and opens with its first state ([`crate::Writer::holding`]).
//!
//! Every conditional write writes bytes unique to its writer (incrementing `swaps` and naming its
//! `holder`), so that a write that landed though its reply was lost is recognised by reading it
//! back. A deletion swaps the record to [`Head::FINAL`], which no writer takes and nothing swaps
//! after. [`read`] joins the taking record with its newest per-epoch state into a [`Head`] view.

use crate::bucket::{self, Bucket, Created, PutMode, Version};
use crate::cell::Kind;
use crate::keys::{Dek, InheritedDek, Kek};
use crate::layout::{self, CellId, Head, Joined, Record};
use crate::lifecycle::{Start, Step};
use crate::{Error, rules};
use bytes::Bytes;

#[cfg(feature = "full")]
pub mod handover;

/// A head as its writer last swapped it, or a taking took it: what it holds, and the version of
/// its object, which its next swap is conditional on.
#[derive(Clone, Debug)]
pub struct Held {
    pub head: Head,
    version: Version,
    /// cladefs: whether this claim has yet to be opened by its writer (doc-33, Take): false once
    /// open, and for a first claim (which opens at once). The writer's alone ([`crate::Writer::holding`], of `full`,
    /// board 16378).
    #[cfg(feature = "full")]
    pub(crate) opens_later: bool,
    /// Predecessor-epoch leftovers observed by `states::freeze` (and any uncleaned own-cell
    /// candidates) carried across a same-epoch clean-close handoff (`CreateCell(take)` ->
    /// `open_cell`, board 18874, step 4). In-memory only; never serialized.
    #[cfg(feature = "full")]
    pub(crate) take_leftovers: std::collections::BTreeSet<String>,
}

impl Held {
    /// The head as its write left it: what a later change of it starts from
    /// ([`crate::lifecycle::Start::Found`]), a read less.
    pub fn read(&self) -> Read {
        Read {
            version: Some(self.version.clone()),
            head: Ok(Some(self.head.clone())),
            trusted: false,
        }
    }

    /// The version of the head object its write left: what a read after finds while no other
    /// write landed since.
    pub(crate) fn version(&self) -> &Version {
        &self.version
    }

    /// Reconstructs a `Held` from a head written directly (for example, by the online storage
    /// upgrade sweeper after conditionally rewriting `<C>head` to bump its epoch and freeze it).
    #[cfg(feature = "full")]
    pub(crate) fn from_written(head: Head, version: Version) -> Self {
        Self {
            head,
            version,
            opens_later: false,
            take_leftovers: std::collections::BTreeSet::new(),
        }
    }
}

/// `cell`'s head as a read, or a write, found it: its object's version, if there is one, which a
/// write of it after is conditional on, and what it holds.
#[derive(Clone, Debug)]
pub struct Read {
    version: Option<Version>,
    /// The head, if there is one; [`Error::Format`] if its object is of another format than this
    /// one, whose objects this reads none of.
    head: Result<Option<Head>, Error>,
    /// cladefs: whether a trusted read found it ([`crate::states::read_trusted`]): no take mid-way,
    /// a record read again after its states, unchanged (doc-33, Trusting a state).
    trusted: bool,
}

impl Read {
    /// No head: where a maker makes one.
    pub(crate) fn none() -> Self {
        Self { version: None, head: Ok(None), trusted: false }
    }

    /// Reconstructs a `Read` from a previously observed head and its exact object version, so a
    /// conditional CAS can be anchored to the pre-check version without retrying against newer
    /// states.
    pub(crate) fn from_observed(version: Version, head: Head) -> Self {
        Self { version: Some(version), head: Ok(Some(head)), trusted: false }
    }

    /// cladefs: what a trusted read found ([`crate::states::read_trusted`]): the head, and the
    /// version of its object, read twice unchanged if it is a record; none if it has none.
    pub(crate) fn trusted(found: Option<(Version, Head)>) -> Self {
        let (version, head) = found.unzip();
        Self { version, head: Ok(head), trusted: true }
    }

    /// cladefs: whether a trusted read found it (doc-33, Trusting a state): a reader acting on its
    /// states may act on it as read, with no read of its own; a [`read`]'s may be a take mid-way,
    /// joined with a state of the epoch taken over that its taker never carries.
    pub fn is_trusted(&self) -> bool {
        self.trusted
    }

    /// The head read, if there was one: [`Error::Format`] if it is of another format than this
    /// one.
    pub fn head(&self) -> Result<Option<Head>, Error> {
        self.head.clone()
    }

    /// cladefs: whether it read the head as `held` left it, its object's version unchanged: no
    /// write of it came since, its taking still `held`'s (board 16305).
    pub fn left_by(&self, held: &Held) -> bool {
        self.version.as_ref() == Some(&held.version)
    }

    /// cladefs: the head as a write of it left it, held, which its writer's next swap is
    /// conditional on: none if there is no head (board 16305, a local fork's making, whose last
    /// write of its child's head is the child writer's taking).
    pub fn into_held(self) -> Result<Option<Held>, Error> {
        Ok(match (self.head?, self.version) {
            (Some(head), Some(version)) => Some(Held {
                head,
                version,
                #[cfg(feature = "full")]
                opens_later: false,
                #[cfg(feature = "full")]
                take_leftovers: std::collections::BTreeSet::new(),
            }),
            _ => None,
        })
    }

    /// The bucket object version observed when this head was read, if any.
    pub fn version(&self) -> Option<&Version> {
        self.version.as_ref()
    }
}

/// cladefs: how many times a read of a record reads it again, a take having landed between
/// its read of the record and its listing of the states ([`Joined::Behind`]), before it gives up,
/// [`Error::Raced`]: each time, another take landed in that window, the record changed.
const BEHIND_REREADS: u32 = 8;

/// cladefs: the longest BUGGIFY holds a read's listing of the states back after its read of the
/// record ([`read`]): past a take's claim, freeze, recovery and first state.
#[cfg(feature = "full")]
const BEHIND_HOLD: std::time::Duration = std::time::Duration::from_secs(2);

/// Reads `cell`'s head, one GET, for a taking of it after ([`take`]), as with other reads a taking
/// needs, at once (TASK-165.11). cladefs: refused, [`bucket::Refused`] (board 5861). Joined with its newest state, read after it (doc-33): the record read again while a take
/// landing between the two leaves a state past it ([`Joined::Behind`], board 16361). A state past
/// a record read again unchanged is no take's: corrupt, as no record before the claim of a state's
/// epoch stands after it.
pub async fn read(bucket: &impl Bucket, cell: CellId) -> Result<Read, bucket::Refused> {
    read_unless(bucket, cell, |_| Ok(())).await
}

/// [`read`], refused at once as `refused` says of what the head object alone holds: its taking,
/// no state read (doc-33). Its refusal is the read's
/// head ([`Read::head`]), after one GET: a take refused for what its record says (stale, deleted,
/// shredded, a fork not made, of another kind) reads none of the cell's states (board 14867).
pub async fn read_unless(
    bucket: &impl Bucket,
    cell: CellId,
    refused: impl Fn(&Head) -> Result<(), Error>,
) -> Result<Read, bucket::Refused> {
    // The version of the record last found behind its states, and how many times it was.
    let (mut behind, mut rereads) = (None, 0);
    loop {
        let Some(object) = bucket::get(bucket, &layout::head(cell)).await? else {
            return Ok(Read::none());
        };
        let version = object.meta.version.clone();
        let head = match of_object(bucket, cell, &object, &refused).await {
            Ok(Joined::Head(head)) => Ok(Some(head)),
            Ok(Joined::Behind) if behind.as_ref() == Some(&version) => Err(Error::Corrupt(
                format!("{cell}: a state of an epoch past its record, which no take changed"),
            )),
            Ok(Joined::Behind) if rereads < BEHIND_REREADS => {
                // Read again at once: the state found landed after its claim, which a read of the
                // record now finds. Behind again, another take landed between: paused first.
                if rereads > 0 {
                    bucket.pause(rereads).await;
                }
                (behind, rereads) = (Some(version), rereads + 1);
                continue;
            }
            Ok(Joined::Behind) => Err(Error::Raced),
            Err(Error::Refused(refused)) => return Err(refused),
            Err(error) => Err(error),
        };
        return Ok(Read { version: Some(version), head, trusted: false });
    }
}

/// What `object`, `cell`'s taking record, says of its head, joined with its newest state read now
/// ([`Head::joined`]), unless `refused` refuses what the record alone holds.
async fn of_object(
    bucket: &impl Bucket,
    cell: CellId,
    object: &bucket::Object,
    refused: impl Fn(&Head) -> Result<(), Error>,
) -> Result<Joined, Error> {
    let record = Record::decode(cell, &object.bytes)?;
    // A record alone doesn't say what a cell left half promoted is ([`Record::promoting`]).
    if record.promoting.is_none()
        && let Joined::Head(taking) = Head::joined(cell, record.clone(), None)?
    {
        refused(&taking)?;
    }
    failpoint!("head::record_read");
    // cladefs: BUGGIFY (board 16361, doc-24): the states listed long after the record was
    // read, as a slow network or a paused process lists them, so that a take, its claim
    // and its taker's first state, lands between ([`Joined::Behind`]).
    #[cfg(feature = "full")]
    if crate::buggify!(0.3) {
        crate::buggify::hold(BEHIND_HOLD).await;
    }
    match crate::states::newest(bucket, cell, (&object.meta.version, &record)).await? {
        crate::states::Newest::Found(state) => Head::joined(cell, record, state),
        // A take landed while the states were read: read anew, as a state past the record.
        crate::states::Newest::Taken => Ok(Joined::Behind),
    }
}

/// `cell`'s head, if it has one: [`Error::Format`] if it is of another format than this one,
/// whose objects this reads none of.
pub async fn get(bucket: &impl Bucket, cell: CellId) -> Result<Option<Head>, Error> {
    read(bucket, cell).await?.head()
}

/// `cell`'s head, if it says the cell is live: an operator's look, to compare with what hosts
/// hold (`cladefs-gc --cells`, TASK-395.4). A fork whose child has no head yet isn't live.
pub async fn live(bucket: &impl Bucket, cell: CellId) -> Result<Option<Head>, Error> {
    Ok(get(bucket, cell).await?.filter(|head| !head.deleted()))
}

/// cladefs: [`get`], of what its taking record alone says: its making, its origin, its taking,
/// its deletion, its `copy`, its `ephemeral_owner`, and its `swaps`, with no progress, reading
/// none of its states (doc-33): one GET a cell. Of a cell left half promoted
/// (`Record::promoting`), falls back to [`get`].
pub async fn get_record(bucket: &impl Bucket, cell: CellId) -> Result<Option<Head>, Error> {
    read_record(bucket, cell).await?.head()
}

/// cladefs: [`live`], of what its taking record alone says: its making, its origin, its taking,
/// with no progress, reading none of its states (doc-33): one GET a cell, for a look over many
/// (`cladefs-gc --cells`, the Worker's `liveCell`).
pub async fn live_record(bucket: &impl Bucket, cell: CellId) -> Result<Option<Head>, Error> {
    Ok(get_record(bucket, cell).await?.filter(|head| !head.deleted()))
}

/// cladefs: `cell`'s head as its taking record alone says it, one GET, joined with no state, its
/// progress none (doc-33). What a change the record alone decides and writes reads
/// ([`Start::ReadRecord`]), and a look at a cell's taking ([`live_record`]). Of a cell left half
/// promoted, whose record alone doesn't say what it is ([`Record::promoting`]), as [`read`] reads
/// it.
pub(crate) async fn read_record(bucket: &impl Bucket, cell: CellId) -> Result<Read, Error> {
    let Some(object) = bucket::get(bucket, &layout::head(cell)).await? else {
        return Ok(Read::none());
    };
    let record = Record::decode(cell, &object.bytes);
    if record.as_ref().is_ok_and(|record| record.promoting.is_some()) {
        return Ok(read(bucket, cell).await?);
    }
    let head = record.and_then(|record| {
        match Head::joined(cell, record, None)? {
            Joined::Head(head) => Ok(head),
            // No state read: none past the record.
            Joined::Behind => Err(Error::Corrupt(format!("{cell}: a record behind none"))),
        }
    });
    // The record alone, no state read: never a trusted read ([`crate::states::read_trusted`]).
    Ok(Read { version: Some(object.meta.version), head: head.map(Some), trusted: false })
}

/// cladefs: whether `now`, a head read now, is still `was` as a recovery from `was` needs it
/// (doc-33): the same taking and the same newest state, as `was` may be a view walked past that
/// state's end, which a read of the head alone never is.
pub fn unchanged(now: Option<&Head>, was: Option<&Head>) -> bool {
    let of = |head: &Head| (head.epoch, head.holder, head.shredded, head.state);
    match (now, was) {
        (Some(now), Some(was)) => of(now) == of(was),
        (None, None) => true,
        _ => false,
    }
}

/// What a taking of a cell writes beside its epoch, holder and token: what the cell lacks, given
/// in the same write.
#[derive(Clone, Default)]
pub struct Taking {
    /// Who takes it: unique to each taking, so that a write of it is recognised.
    pub holder: u64,
    /// The fencing token of the taker's placement.
    pub token: u64,
    /// The local directory it writes the cell in, which the record names from then on
    /// ([`layout::Record::copy`]); none of a taker with none, nor of a backup peer's own
    /// ([`Still::Peer`]).
    pub copy: Option<u64>,
    /// The kind the cell is of, given it if it has none: refused if it has another
    /// ([`Error::OtherKind`]), as a cell has one (doc-20).
    pub kind: Option<Kind>,
    /// cladefs: the keys given a head with none, as found when they were made
    /// ([`crate::keys::taking`]).
    pub keys: Option<Given>,
    /// cladefs (board 16717): operator disaster-recovery override allowing takeover of a cell
    /// whose WAL's backup peer is unavailable, clearing [`layout::Record::wal_peer`] and
    /// discarding any un-uploaded commits that only lived there.
    pub force_drop_wal: bool,
    /// cladefs (board 16717): optional explicit fsync durability level to record in
    /// `Head::level` on takeover (`None` preserves the existing head's `level`).
    pub level: Option<layout::Fsync>,
    /// Whether this host supports process-scoped NVMe Peer WAL (`Fsync::Wal`,
    /// `docs/design/peer-wal.md`).
    pub peer_wal_enabled: bool,
    /// What the head has to say still: [`Error::Fenced`] otherwise.
    pub still: Still,
    /// Per-process lease ID of the extent daemon opening this persistent cell
    /// (`layout::Record::open_host`, storage 15 / bucket layout 47). Cleared to `None` on clean
    /// close once all durable commits are uploaded; omitted when writing layout 46 under the
    /// storage-14 ratchet.
    pub open_host: Option<u64>,
}

/// cladefs: what a cell's head has to say still for a taking to go on, asked of every head its
/// conditional write would go over: so that a taking made for what its host held of the cell never
/// fences whoever took the cell since.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Still {
    /// Nothing: a placement takes the cell from whoever has it.
    #[default]
    Anything,
    /// It names this backup peer, still at `epoch` (initially `peer.epoch`, or the epoch of this
    /// backup peer's own prior orphan-drain attempt if its upload failed transiently and is being
    /// retried): the peer's own drain of what a crashed writer left with it, never fencing a
    /// replacement writer that took `<C>head` since. The cell stays in the directory the head
    /// names: the writer's, which has all that the peer has, and is what is left of the cell
    /// should the peer go before it uploaded that.
    Peer { peer: layout::WalPeer, epoch: u64 },
    /// It names the directory the taking writes the cell in ([`Taking::copy`]): an upload of what
    /// that directory holds, with nobody asking for the cell here.
    Here,
}

impl Still {
    /// [`Error::Fenced`] if `head` says it no more, to a taking in the directory `copy`.
    pub fn check(&self, head: &Head, copy: Option<u64>) -> Result<(), Error> {
        let still = match self {
            Self::Anything => true,
            Self::Peer { peer, epoch } => {
                head.wal_peer.as_ref() == Some(peer) && head.epoch == *epoch
            }
            Self::Here => head.is_in(copy),
        };
        still.then_some(()).ok_or(Error::Fenced)
    }
}

impl std::fmt::Debug for Taking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Taking")
            .field("holder", &self.holder)
            .field("token", &self.token)
            .field("copy", &self.copy)
            .field("kind", &self.kind)
            .field("keys", &self.keys)
            .field("force_drop_wal", &self.force_drop_wal)
            .field("level", &self.level)
            .field("peer_wal_enabled", &self.peer_wal_enabled)
            .field("still", &self.still)
            .field("open_host", &self.open_host)
            .finish()
    }
}

/// cladefs: keys a taking gives the head it takes, made for the head as found then
/// ([`crate::keys::taking`]): a KEK if it had none, and its first DEK, with those it inherits,
/// if it had none. Given only if the head is still without them: else the taking stops, its keys
/// to be made anew ([`Error::Raced`]).
#[derive(Clone, Debug)]
pub struct Given {
    pub kek: Option<Kek>,
    pub deks: Option<(Vec<Dek>, Vec<InheritedDek>)>,
}

impl Given {
    /// Whether these were made for `head`: its KEKs and DEKs as they found them.
    fn fits(&self, head: &Head) -> bool {
        self.kek.is_some() == head.keks.is_empty() && self.deks.is_some() == head.deks.is_empty()
    }
}

/// Checks whether `head` of `cell` may be taken by a placement with fencing `token` and `kind` and
/// returns the cell's resolved kind, without
/// writing to the bucket (board 14867): callers run this before creating local disk state or
/// recovering checkpoints and segments from object storage so stale, deleted, shredded, ephemeral,
/// or wrong-kind cells fail immediately after the single head read.
pub fn check_takeable(
    cell: CellId,
    head: &Head,
    token: u64,
    kind: Option<Kind>,
) -> Result<Option<Kind>, Error> {
    head.writable()?;
    if head.deleted() {
        return Err(Error::Deleted);
    }
    if head.shredded {
        return Err(crate::keys::shredded(cell));
    }
    if head.ephemeral_owner.is_some() {
        return Err(Error::Stale);
    }
    if rules().tokens && head.token > token {
        return Err(Error::Stale);
    }
    match (head.kind, kind) {
        (Some(had), Some(kind)) if had != kind => Err(Error::OtherKind(had.name())),
        (had, given) => Ok(had.or(given)),
    }
}

/// Whether the backup peer `head` names was declared lost. Only a declaration for the incarnation
/// in this particular read authorizes clearing it: never carry this decision over a failed
/// conditional write.
pub async fn peer_lost(bucket: &impl Bucket, head: &Head) -> Result<bool, Error> {
    match &head.wal_peer {
        Some(peer) => bucket.wal_lost(peer.incarnation).await,
        None => Ok(false),
    }
}

pub(crate) async fn race<T>(
    cancel: &mut Option<futures::future::BoxFuture<'static, ()>>,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    let Some(signal) = cancel.as_mut() else {
        return Some(fut.await);
    };
    let mut fut = std::pin::pin!(fut);
    match futures::future::select(signal.as_mut(), fut.as_mut()).await {
        futures::future::Either::Left(((), _)) => None,
        futures::future::Either::Right((value, _)) => Some(value),
    }
}

/// Takes `cell`'s head as [`Taking`] says, of the epoch after its last, starting from `read`,
/// what a read of it before found ([`read`]): its write is conditional on what `read` found, so
/// that another's taking since, which changed it, is read and gone on from. What it named, the
/// segments the cell holds and its newest checkpoint, kept. Refused for a cell with no head, which
/// its maker makes ([`crate::lifecycle::create`]) and a taking never ([`Error::NoCell`]): one being
/// made, or removed, too; for a deleted cell's ([`Error::Deleted`]), a shredded one's, a fork's not
/// made ([`Error::NoCell`]), one a later placement took, whose token is higher ([`Error::Stale`]),
/// and one whose keys changed from those
/// [`Taking::keys`] were made for ([`Error::Raced`]).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub async fn take(
    bucket: &impl Bucket,
    cell: CellId,
    found: Read,
    taking: &Taking,
) -> Result<Held, Error> {
    take_cancellable(bucket, cell, found, taking, &mut None)
        .await
        .map(|held| held.expect("no cancellation signal"))
}

/// Stop during read-only preparation. Once a conditional write starts it must
/// resolve, including a read-back when its reply was lost.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) async fn take_cancellable(
    bucket: &impl Bucket,
    cell: CellId,
    found: Read,
    taking: &Taking,
    cancel: &mut Option<futures::future::BoxFuture<'static, ()>>,
) -> Result<Option<Held>, Error> {
    let (holder, token) = (taking.holder, taking.token);
    let mut found = found;
    loop {
        let Some(head) = found.head()? else { return Err(Error::NoCell) };
        let lost = if !taking.force_drop_wal {
            let Some(answer) = race(cancel, peer_lost(bucket, &head)).await else {
                return Ok(None);
            };
            answer?
        } else {
            false
        };
        let kind = check_takeable(cell, &head, token, taking.kind)?;
        taking.still.check(&head, taking.copy)?;
        let epoch = head
            .epoch
            .checked_add(1)
            .filter(|&next_epoch| next_epoch < Head::FINAL)
            .ok_or_else(|| Error::Corrupt(format!("{cell}: head epoch exhausted")))?;
        let next_wal_peer = if lost {
            None
        } else if taking.force_drop_wal {
            if let Some(dropped) = &head.wal_peer {
                log::warn!(
                    "cladefs: force-dropping peer WAL {} ({}) from cell {cell} on takeover \
                     (epoch {} -> {epoch})",
                    dropped.addr,
                    dropped.incarnation,
                    head.epoch
                );
            }
            None
        } else if !crate::rules().wal_preserve_on_take {
            None
        } else {
            // Preserve `head.wal_peer` across takes (`preserve_peer_on_take`) until recovery
            // fences & reads the peer and uploads its tail to object storage.
            head.wal_peer.clone()
        };
        let level = taking.level.or(head.level);
        if level == Some(layout::Fsync::Wal) && !taking.peer_wal_enabled {
            return Err(Error::WalUnavailable { cell });
        }
        // A backup peer only uploads for the cell in the directory the head names; any other taker
        // says its own.
        let copy = if matches!(taking.still, Still::Peer { .. }) { head.copy } else { taking.copy };
        let mut next = Head {
            epoch,
            holder,
            token,
            copy,
            kind,
            wal_peer: next_wal_peer,
            open_host: taking.open_host,
            level,
            ..head.clone()
        };
        // Whether its writer opens the taking lazily after the claim.
        #[cfg(feature = "full")]
        let mut opens_later = false;
        let first = head.opened_epoch().is_none();
        // A record taken before names the epoch it opened, or a state: neither of
        // them, its states are gone, never a cell to open at its first segment (review 721).
        if first && head.epoch > 0 {
            return Err(Error::Corrupt(format!(
                "{cell}: a record of epoch {} naming no epoch opened, nor any state",
                head.epoch
            )));
        }
        if first {
            // A cell never opened, nothing to carry: its first claim opens it at once.
            next.opened = Some(epoch);
        } else {
            #[cfg(feature = "full")]
            {
                opens_later = true;
            }
        }
        // cladefs: naming what it named, its versions among them (rule `versions_carried`,
        // TASK-476); without the rule, as a test shows it needed, none.
        if !rules().versions_carried {
            next.versions.clear();
        }
        if let Some(given) = &taking.keys {
            if !given.fits(&next) {
                return Err(Error::Raced);
            }
            next.keks.extend(given.kek.clone());
            if let Some((deks, inherited)) = given.deks.clone() {
                (next.deks, next.inherited) = (deks, inherited);
            }
        }
        #[cfg(feature = "full")]
        crate::buggify::probe("bucket_head_take_cas");
        match write(bucket, cell, &found, next).await {
            Ok(held) => {
                if lost && let Some(peer) = &head.wal_peer {
                    log::warn!(
                        "cladefs: cell {cell} recovered from bucket after declared loss of WAL backup peer {} (epoch {epoch}), unuploaded commits lost",
                        peer.incarnation
                    );
                }
                #[cfg(feature = "full")]
                if level == Some(layout::Fsync::Wal) || head.wal_peer.is_some() {
                    crate::trace_peer_wal!(
                        Some(cell),
                        crate::spec_trace::PeerWalEventKind::Take {
                            head_epoch: held.head.epoch,
                            head_peer: held.head.wal_peer.as_ref().map(Into::into),
                            as_orphan_drain: matches!(taking.still, Still::Peer { .. }),
                            forced_lost: lost || taking.force_drop_wal,
                        }
                    );
                }
                #[cfg(feature = "full")]
                let held = Held { opens_later, ..held };
                return Ok(Some(held));
            }
            Err(Unwritten::Changed) => {
                let Some(next) = race(cancel, read(bucket, cell)).await else { return Ok(None) };
                found = next?;
            }
            Err(Unwritten::Refused(refused)) => return Err(refused.into()),
            Err(Unwritten::Invalid(err)) => return Err(err),
        }
    }
}

/// Swaps `cell`'s head from `held`, as its holder last wrote it, to `next`: with the condition
/// that it is still what that write left (rule `head_swap`), and so that taking still, which it
/// fails otherwise ([`Error::Fenced`]): another taking, or the cell's deletion or shredding,
/// swapped it since, or the collector removed it.
pub async fn swap(
    bucket: &impl Bucket,
    cell: CellId,
    held: &Held,
    next: Head,
) -> Result<Held, Error> {
    #[cfg(feature = "full")]
    crate::buggify::probe("bucket_head_swap_cas");
    write(bucket, cell, &held.read(), next).await.map_err(swap_error)
}

/// Conditionally updates `Head::open_host` on `held` in place without bumping the epoch (for
/// same-host reopen from `Host::takings` after a clean close cleared `open_host = None`).
/// Preserves `take_leftovers` across the swap. When `target_open_host.is_some()`, always performs
/// a conditional swap advancing `swaps` and the object ETag so a reopen invalidates any earlier
/// pre-reopen snapshot or empty lease pong (even if a prior close left `open_host` populated).
/// Returns `Error::Fenced` if `<C>head` changed concurrently since `held` was written.
#[cfg(feature = "full")]
pub async fn set_open_host(
    bucket: &impl Bucket,
    cell: CellId,
    held: &Held,
    open_host: Option<u64>,
) -> Result<Held, Error> {
    let storage = bucket.ratchet().storage();
    let target_open_host = if layout::format_for_storage(storage)? >= crate::host_lease::MIN_FORMAT
    {
        open_host
    } else {
        None
    };
    if target_open_host.is_none() && held.head.open_host.is_none() {
        return Ok(held.clone());
    }
    let mut next = held.head.clone();
    next.open_host = target_open_host;
    let mut swapped = swap(bucket, cell, held, next).await?;
    swapped.take_leftovers = held.take_leftovers.clone();
    Ok(swapped)
}

fn swap_error(unwritten: Unwritten) -> Error {
    match unwritten {
        // cladefs: refused by the bucket, not fenced (board 5861).
        Unwritten::Refused(refused) => refused.into(),
        Unwritten::Changed => {
            #[cfg(feature = "full")]
            {
                crate::buggify::probe("bucket_head_fenced");
                crate::buggify::state_tag_str(crate::buggify::state_slot::LIFECYCLE, "head_fenced");
            }
            Error::Fenced
        }
        Unwritten::Invalid(err) => err,
    }
}

/// Why a [`write`] wrote nothing.
#[derive(Debug)]
pub(crate) enum Unwritten {
    /// Another's write came first, or the head is no longer there, removed: no write but its
    /// maker's creates it.
    Changed,
    /// cladefs: the bucket refused the write, for good (board 5861).
    Refused(bucket::Refused),
    /// What was to be written can't be, or not over what is there.
    Invalid(Error),
}

impl From<formats::GateError> for Unwritten {
    fn from(error: formats::GateError) -> Self {
        Self::Invalid(error.into())
    }
}

impl From<bucket::Refused> for Unwritten {
    fn from(refused: bucket::Refused) -> Self {
        Self::Refused(refused)
    }
}

/// Writes `next`, the head after the one `found` holds, conditional on it being still what
/// `found` saw (rule `head_swap`; without it, as a test shows it needed, whatever is there). A
/// write that landed though its answer was lost, its bytes read back, is its own.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) async fn write(
    bucket: &impl Bucket,
    cell: CellId,
    found: &Read,
    next: Head,
) -> Result<Held, Unwritten> {
    // One more than the head found's: bytes of its own ([`Head::swaps`]).
    let swaps = match found.head.as_ref().ok().and_then(Option::as_ref) {
        None => 0,
        Some(head) => head.swaps.checked_add(1).ok_or_else(|| {
            Unwritten::Invalid(Error::Corrupt(format!("{cell}: head swaps exhausted")))
        })?,
    };
    let mut next = Head { swaps, ..next };
    // A head that failed to decode stopped its writer before ([`Read::head`]'s `?`): none here is
    // a head not there.
    let found_head = found.head.as_ref().ok().and_then(Option::as_ref);
    // A claim's progress is its writer's to freeze and state, none of the record's.
    if let Some(found) = found_head
        && (found.epoch == next.epoch || next.deleted())
    {
        unprogressed(cell, found, &next).map_err(Unwritten::Invalid)?;
    }
    let (format, bytes) = (Record::of(&next).encode_for_storage(bucket.ratchet().storage()))
        .map_err(Unwritten::Invalid)?;
    next.format = format;
    if format < crate::host_lease::MIN_FORMAT {
        next.open_host = None;
    }
    let key = layout::head(cell);
    let version = match rules().head_swap {
        true => {
            // A head found was found in an object: a write of none is a maker's ([`birth`]).
            let Some(seen) = &found.version else { return Err(Unwritten::Changed) };
            match bucket::update(bucket, &key, bytes, seen).await? {
                bucket::Updated::Updated(version) => version,
                bucket::Updated::Changed => return Err(Unwritten::Changed),
            }
        }
        false => overwrite(bucket, &key, Bytes::from(bytes)).await?,
    };
    Ok(Held {
        head: next,
        version,
        #[cfg(feature = "full")]
        opens_later: false,
        #[cfg(feature = "full")]
        take_leftovers: std::collections::BTreeSet::new(),
    })
}

/// cladefs: refuses a write of a taking record that changes progress, which states alone hold
/// (doc-33), except the versions a deletion gives up.
fn unprogressed(cell: CellId, found: &Head, next: &Head) -> Result<(), Error> {
    let progress =
        |head: &Head| (head.end, head.runs.clone(), head.checkpoint, head.dropped.clone());
    let versions = next.deleted() || found.versions == next.versions;
    match progress(found) == progress(next) && versions {
        true => Ok(()),
        false => Err(Error::Corrupt(format!(
            "{cell}: its head is a taking record, whose progress only its writer's states \
             change (doc-33)"
        ))),
    }
}

/// Makes `cell`'s head `head`, its maker's: one create, which decides whose the cell is, its swaps
/// none yet. One there already, another's, is what it fails with ([`Unwritten::Changed`]);
/// refused, [`Unwritten::Refused`].
pub(crate) async fn birth(
    bucket: &impl Bucket,
    cell: CellId,
    head: Head,
) -> Result<Held, Unwritten> {
    let mut head = Head { swaps: 0, ..head };
    let (format, bytes) = (Record::of(&head).encode_for_storage(bucket.ratchet().storage()))
        .map_err(Unwritten::Invalid)?;
    head.format = format;
    if format < crate::host_lease::MIN_FORMAT {
        head.open_host = None;
    }
    match bucket::create(bucket, &layout::head(cell), bytes).await? {
        Created::Created(version) => Ok(Held {
            head,
            version,
            #[cfg(feature = "full")]
            opens_later: false,
            #[cfg(feature = "full")]
            take_leftovers: std::collections::BTreeSet::new(),
        }),
        Created::Exists(_) => Err(Unwritten::Changed),
    }
}

/// Changes `cell`'s head as `step` says of what is there, starting from `start`, until it writes
/// nothing or what it writes lands, read again whenever another's write came first: a head made
/// ([`birth`]) where none is, the next swap of one there ([`write`]). With the head as it left it.
pub(crate) async fn change_leaving<R>(
    bucket: &impl Bucket,
    cell: CellId,
    start: Start<Read>,
    mut step: impl FnMut(Option<Head>) -> Result<Step<Head, R>, Error>,
) -> Result<(R, Read), Error> {
    let record_only = matches!(start, Start::ReadRecord);
    let mut found = match start {
        Start::Read => read(bucket, cell).await?,
        Start::ReadRecord => read_record(bucket, cell).await?,
        Start::Create => Read::none(),
        Start::Found(found) => found,
    };
    loop {
        let current = found.head()?;
        let (next, result) = match step(current.clone())? {
            Step::Stop(result) => return Ok((result, found)),
            Step::Write(next, result) => (next, result),
        };
        let written = match &current {
            None => birth(bucket, cell, next).await,
            Some(_) => write(bucket, cell, &found, next).await,
        };
        match written {
            Ok(held) => return Ok((result, held.read())),
            Err(Unwritten::Changed) if record_only => found = read_record(bucket, cell).await?,
            Err(Unwritten::Changed) => found = read(bucket, cell).await?,
            Err(Unwritten::Refused(refused)) => return Err(refused.into()),
            Err(Unwritten::Invalid(err)) => return Err(err),
        }
    }
}

/// Writes `bytes` at `key` whatever is there: its version; refused, [`bucket::Refused`].
async fn overwrite(
    bucket: &impl Bucket,
    key: &str,
    bytes: Bytes,
) -> Result<Version, bucket::Refused> {
    let mut failures = 0;
    loop {
        match bucket.put(key, bytes.clone(), PutMode::Overwrite).await {
            Ok(version) => return Ok(version),
            Err(bucket::Error::Refused(refusal)) => {
                return Err(bucket::Refused { key: key.to_owned(), refusal });
            }
            // Out of reach: asked again, as every request of a bucket is.
            Err(_) => {
                failures += 1;
                bucket.pause(failures).await;
            }
        }
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::lifecycle;
    use crate::object_bucket::ObjectBucket;
    use std::sync::Arc;

    /// A backup peer of a WAL attached by the writer of `epoch`.
    fn peer(epoch: u64) -> layout::WalPeer {
        let incarnation = layout::WalId::Boot(0xdead_beef_0001);
        layout::WalPeer { epoch, incarnation, addr: "127.0.0.1:7070".into() }
    }

    /// `cell` created and taken at token 8 by a Peer WAL writer, its backup peer attached.
    async fn attached(bucket: &ObjectBucket, cell: CellId) -> Held {
        lifecycle::create(bucket, cell, 1).await.unwrap();
        let taking = Taking {
            holder: 1,
            token: 8,
            kind: Some(Kind::Disk),
            level: Some(layout::Fsync::Wal),
            peer_wal_enabled: true,
            ..Taking::default()
        };
        let held = take(bucket, cell, read(bucket, cell).await.unwrap(), &taking).await.unwrap();
        let next = Head { wal_peer: Some(peer(held.head.epoch)), ..held.head.clone() };
        swap(bucket, cell, &held, next).await.unwrap()
    }

    #[tokio::test]
    async fn cancellation_during_loss_lookup_preserves_the_peer_and_epoch() {
        use crate::faults::{Fault, Faults, Faulty};
        use std::time::Duration;

        let faults = Faults::new(Duration::ZERO, None);
        let store = Faulty::new(Arc::new(object_store::memory::InMemory::new()), faults.clone());
        let bucket = ObjectBucket::new(Arc::new(store), "");
        let cell = layout::test_cell(101);
        let attached = attached(&bucket, cell).await;
        let lost = attached.head.wal_peer.as_ref().unwrap().incarnation;
        crate::wal_loss::declare(&bucket, lost, "lost").await.unwrap();
        let taking = Taking { holder: 10, token: 9, peer_wal_enabled: true, ..Taking::default() };
        faults.set(Fault { latency: Duration::from_secs(60), ..Default::default() });
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut cancel: Option<futures::future::BoxFuture<'static, ()>> =
            Some(Box::pin(async move { rx.await.unwrap() }));
        let mut attempt =
            Box::pin(take_cancellable(&bucket, cell, attached.read(), &taking, &mut cancel));
        assert!(futures::poll!(&mut attempt).is_pending());
        tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), attempt).await.unwrap().unwrap().is_none()
        );
        faults.set(Fault::default());
        let after = get(&bucket, cell).await.unwrap().unwrap();
        assert_eq!((after.epoch, after.wal_peer), (attached.head.epoch, attached.head.wal_peer));
    }
}
