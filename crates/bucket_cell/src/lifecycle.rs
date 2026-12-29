// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cells' lives, as their heads say them ([`Head`], TASK-515): creating a cell, forking one,
//! deleting one. A taking is [`crate::head::take`]'s.
//!
//! A fork is of a version: its child's head alone, which writes nothing of the version's cell's,
//! so that any number of hosts fork one at once ([`fork_version`]).
//!
//! cladefs: every change of a head but a taking's and its writer's swaps, and of a collector lease,
//! is a [`transition`], one compare-and-swap loop, of what it found to what it writes
//! (TASK-160.14).

#[cfg(feature = "full")]
use crate::State;
use crate::bucket::{self, Bucket, Created, Object, Updated};
use crate::head::{self, Read};
#[cfg(feature = "full")]
use crate::keys::Parents;
#[cfg(any(feature = "full", feature = "wasm-client"))]
use crate::layout::Origin;
use crate::layout::{self, CellId, Head};
#[cfg(any(feature = "full", feature = "wasm-client"))]
use crate::record::Made;
#[cfg(feature = "full")]
use crate::recovery;
use crate::{Error, rules};
use futures::StreamExt as _;
use serde::Serialize;
#[cfg(feature = "full")]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "full")]
use std::sync::Arc;

/// What a [`transition`] makes of the object it found.
pub(crate) enum Step<T, R> {
    /// Writes `T` in place of what it found, if that is still there, and gives `R`.
    Write(T, R),
    /// Writes nothing, and gives `R`.
    Stop(R),
}

/// What a [`transition`] starts from: of an object, or of a cell's head ([`head::Read`]).
pub enum Start<F = Option<Object>> {
    /// What a read finds.
    Read,
    /// cladefs: of a cell's head, what a read of its object alone finds: of a taking record of 39,
    /// the record with no state read (doc-33, [`head::read_record`]), for a change the record alone
    /// decides and writes, a deletion's CAS ("DeleteCell is one CAS"). Of any other object, as
    /// [`Start::Read`].
    ReadRecord,
    /// Nothing, as a create expects: one that finds something there reads it from its answer.
    Create,
    /// What a read before found: a write after it finds the object changed, if another's write
    /// came between, and reads it again, as it does after its own read.
    Found(F),
}

/// Changes the object at `key`, which `decode` reads, as `step` says of what is there, if anything,
/// starting from `start`: by a create where nothing is, and a conditional update otherwise, given
/// to `step` again, from what is there then, whenever another's write came first, until it writes
/// nothing or what it writes lands. A write of it that landed though its answer was lost is taken
/// for its own ([`bucket::create`], [`bucket::update`]), so that what `step` writes must differ
/// from every other writer's: a head names its owner and holder, a lease its holder.
pub(crate) async fn transition<T: Serialize, R>(
    bucket: &impl Bucket,
    key: &str,
    start: Start,
    decode: impl Fn(&[u8]) -> Result<T, Error>,
    step: impl FnMut(Option<T>) -> Result<Step<T, R>, Error>,
) -> Result<R, Error> {
    Ok(transition_leaving(bucket, key, start, decode, step).await?.0)
}

/// [`transition`], with the object it left at `key`: what it wrote, of the version its write
/// made, or what it found and stopped at, none if nothing was there (TASK-449). A later
/// transition of the object starts from it ([`Start::Found`]), a read less, its write conditional
/// on that version as on one a read found.
pub(crate) async fn transition_leaving<T: Serialize, R>(
    bucket: &impl Bucket,
    key: &str,
    start: Start,
    decode: impl Fn(&[u8]) -> Result<T, Error>,
    mut step: impl FnMut(Option<T>) -> Result<Step<T, R>, Error>,
) -> Result<(R, Option<Object>), Error> {
    let mut found = match start {
        Start::Read | Start::ReadRecord => bucket::get(bucket, key).await?,
        Start::Create => None,
        Start::Found(found) => found,
    };
    loop {
        let current = found.as_ref().map(|object| decode(&object.bytes)).transpose()?;
        let (next, result) = match step(current)? {
            Step::Stop(result) => return Ok((result, found)),
            Step::Write(next, result) => (next, result),
        };
        let bytes = layout::encode(&next);
        let written = |version| Object::written(key, bytes.clone(), version, bucket.now());
        found = match found {
            None => match bucket::create(bucket, key, bytes.clone()).await? {
                Created::Created(version) => return Ok((result, Some(written(version)))),
                Created::Exists(object) => Some(object),
            },
            Some(object) => {
                match bucket::update(bucket, key, bytes.clone(), &object.meta.version).await? {
                    Updated::Updated(version) => return Ok((result, Some(written(version)))),
                    Updated::Changed => bucket::get(bucket, key).await?,
                }
            }
        };
    }
}

/// Changes `cell`'s head as `step` says ([`head::change_leaving`]).
pub(crate) async fn change<R>(
    bucket: &impl Bucket,
    cell: CellId,
    start: Start<Read>,
    step: impl FnMut(Option<Head>) -> Result<Step<Head, R>, Error>,
) -> Result<R, Error> {
    Ok(change_leaving(bucket, cell, start, step).await?.0)
}

/// Changes `cell`'s head as [`change`] does, with the head it left.
async fn change_leaving<R>(
    bucket: &impl Bucket,
    cell: CellId,
    start: Start<Read>,
    step: impl FnMut(Option<Head>) -> Result<Step<Head, R>, Error>,
) -> Result<(R, Read), Error> {
    head::change_leaving(bucket, cell, start, step).await
}

/// Creates `cell`, of no parent, of `owner`, which its maker chose at random, never taken: its
/// first taking gives it its keys and kind ([`head::take`]). Returns whether it made it: a head
/// there already, whoever's, being made or not, is left as it is.
#[cfg(any(feature = "full", feature = "wasm-client"))]
pub async fn create(bucket: &impl Bucket, cell: CellId, owner: u64) -> Result<bool, Error> {
    let head = Head::of(Made::Root, owner);
    change(bucket, cell, Start::Create, |found| match found {
        None => Ok(Step::Write(head.clone(), true)),
        Some(_) => Ok(Step::Stop(false)),
    })
    .await
}

/// cladefs: creates `child` as a fork of `origin` using pre-built keys (for `wasm-client` callers).
#[cfg(any(feature = "full", feature = "wasm-client"))]
#[allow(
    clippy::too_many_arguments,
    reason = "internal helper takes explicit parameters without an extra wrapper struct"
)]
pub async fn create_fork_head(
    bucket: &impl Bucket,
    origin: Origin,
    version: u64,
    child: CellId,
    owner: u64,
    kind: crate::cell::Kind,
    keks: Vec<crate::keys::Kek>,
    deks: Vec<crate::keys::Dek>,
    inherited: Vec<crate::keys::InheritedDek>,
) -> Result<Head, Error> {
    let crosses = layout::crosses(origin.parent, child.tenant);
    let check_parent = |parent: Option<&Head>| -> Result<(), Error> {
        let Some(p) = parent else {
            return Err(Error::Deleted);
        };
        if p.shredded {
            return Err(Error::Kms(format!("cell {} was shredded", origin.parent)));
        }
        if p.deleted() {
            return Err(Error::Deleted);
        }
        let named = p.version(version).filter(|v| v.at == origin.at && v.epoch == origin.epoch);
        if rules().forks_check_versions && named.is_none() {
            return Err(Error::Deleted);
        }
        if crosses && !named.is_some_and(|v| v.shared) {
            return Err(Error::NotShared(origin.parent));
        }
        Ok(())
    };

    if crosses {
        let parent = crate::states::trusted_waiting(bucket, origin.parent).await?;
        check_parent(parent.as_ref())?;
    }

    let made = match rules().forks_pending {
        true => Made::Forking { origin, version },
        false => Made::Clone(origin),
    };
    let mut initial = Head::of(made, owner);
    initial.kind = Some(kind);
    initial.keks = keks;
    initial.deks = deks;
    initial.inherited = inherited;

    let (making, left) = change_leaving(bucket, child, Start::Create, |found| match found {
        None => Ok(Step::Write(initial.clone(), true)),
        Some(found) if !found.is_child_of(owner) => Err(Error::IdTaken(child)),
        Some(found) if found.deleted() => Err(Error::Deleted),
        Some(found) => Ok(Step::Stop(found.forking().is_some())),
    })
    .await?;

    if !making {
        return left.head()?.ok_or(Error::NoCell);
    }

    let ref_key = layout::reference(origin.parent, origin.at, child);
    let mut ref_written = false;
    if rules().references {
        let format = layout::format_for_storage(bucket.ratchet().storage())?;
        let bytes = layout::encode(&layout::Reference::of_format(owner, format));
        bucket::create(bucket, &ref_key, bytes).await?;
        ref_written = true;
    }

    // Transient errors (e.g. `Error::Raced` while waiting on a parent takeover, or bucket I/O
    // outages) leave the pending `Made::Forking` head and reference resumable on retry. Only a
    // definitive parent refusal (missing/deleted/shredded parent, missing version, or unshared
    // cross-tenant version) terminally abandons the pending child head.
    let parent = crate::states::trusted_waiting(bucket, origin.parent).await?;
    if let Err(err) = check_parent(parent.as_ref()) {
        let abandoned = change(bucket, child, Start::Found(left), |found| match found {
            Some(h) if !h.deleted() && h.forking().is_some() => Ok(Step::Write(
                Head { epoch: Head::FINAL, holder: 0, token: u64::MAX, versions: Vec::new(), ..h },
                true,
            )),
            Some(h) if h.deleted() => Ok(Step::Stop(true)),
            _ => Ok(Step::Stop(false)),
        })
        .await;
        if ref_written && rules().references && matches!(abandoned, Ok(true)) {
            // Best-effort cleanup of abandoned fork reference; the collector retires any leftover.
            let _ = retire_one(bucket, &ref_key).await;
        }
        return Err(err);
    }

    let (_, final_head) = change_leaving(bucket, child, Start::Found(left), |found| match found {
        Some(h) if h.deleted() => Err(Error::Deleted),
        Some(mut h) if h.forking().is_some() => {
            h.made = Made::Clone(origin);
            Ok(Step::Write(h, ()))
        }
        Some(_) => Ok(Step::Stop(())),
        None => Err(Error::NoCell),
    })
    .await?;

    final_head.head()?.ok_or(Error::NoCell)
}

/// cladefs: creates `cell`'s head `head` in its final form, already taken by its first writer
/// (board 16305, doc-33 "Cells made off the bucket path"): one create of a new key, which no bucket
/// spaces as it spaces a key's rewrites, and its own write landed though its answer was lost is
/// its own ([`bucket::create`]). A head there already, another's, is [`Error::IdTaken`]. Returns
/// the head as held, which its writer's next swap is conditional on.
#[cfg(feature = "full")]
pub async fn create_taken(
    bucket: &impl Bucket,
    cell: CellId,
    head: Head,
) -> Result<head::Held, Error> {
    let held = head::birth(bucket, cell, head).await.map_err(|unwritten| match unwritten {
        head::Unwritten::Changed => Error::IdTaken(cell),
        head::Unwritten::Refused(refused) => refused.into(),
        head::Unwritten::Invalid(err) => err,
    })?;
    if held.head.level == Some(layout::Fsync::Wal) {
        crate::trace_peer_wal!(
            Some(cell),
            crate::spec_trace::PeerWalEventKind::Take {
                head_epoch: held.head.epoch,
                head_peer: held.head.wal_peer.as_ref().map(Into::into),
                as_orphan_drain: false,
                forced_lost: false,
            }
        );
    }
    Ok(held)
}

/// cladefs: writes the reference of the fork of `origin` to `child`, whose owner is `owner`, under
/// the parent's cell ([`layout::reference`], TASK-395.3): create-only, its bytes the fork's alone
/// ([`layout::Reference`]), so that every writer of it, and a write landed though its answer was
/// lost, writes the same. One there already stands, whatever its bytes: a pass keeps by its key.
#[cfg(feature = "full")]
async fn refer(
    bucket: &impl Bucket,
    origin: Origin,
    child: CellId,
    owner: u64,
) -> Result<(), Error> {
    let key = layout::reference(origin.parent, origin.at, child);
    let format = layout::format_for_storage(bucket.ratchet().storage())?;
    let bytes = layout::encode(&layout::Reference::of_format(owner, format));
    bucket::create(bucket, &key, bytes).await?;
    Ok(())
}

/// cladefs: retires the references at `keys` ([`layout::reference`]), garbage for good, under any
/// cells: marks each ([`layout::retired`]), then deletes them, many at once (TASK-395.13,
/// TASK-395.14). One a writer whose read of its child's head came before writes again after, the
/// pass over its parent's cell deletes, by its mark. Without the rule, as a test shows it needed,
/// deleted alone.
pub(crate) async fn retire(bucket: &impl Bucket, keys: &[&str]) -> Result<(), Error> {
    if rules().retirements_marked {
        let marks: Vec<String> = keys.iter().filter_map(|key| layout::retired_of(key)).collect();
        // The creates' futures made first, as `bucket::delete_all`'s batches are: a stream mapping
        // them in holds the closure in its type, which a future awaiting this one is then not seen
        // to be `Send` with.
        let format = layout::format_for_storage(bucket.ratchet().storage())?;
        let marking: Vec<_> = marks.iter().map(|mark| mark_retired(bucket, mark, format)).collect();
        let marked: Vec<Result<(), bucket::Refused>> =
            futures::stream::iter(marking).buffer_unordered(MARKS_AT_ONCE).collect().await;
        marked.into_iter().collect::<Result<(), _>>()?;
    }
    bucket::delete_all(bucket, keys).await?;
    Ok(())
}

/// How many references' marks [`retire`] writes at once.
const MARKS_AT_ONCE: usize = 16;

/// Writes the mark `key` ([`layout::retired`]), of version `format` of [`layout::FORMAT`]: there
/// already, it stands, its bytes everyone's.
async fn mark_retired(bucket: &impl Bucket, key: &str, format: u32) -> Result<(), bucket::Refused> {
    bucket::create(bucket, key, layout::encode(&layout::Retired { format })).await.map(drop)
}

/// [`retire`]s the reference at `key` alone, a request a step, with no stream of batches, so that a
/// writer's future, which the uploader's runtime needs `Send`, may await it (TASK-395.10).
#[cfg(any(feature = "full", feature = "wasm-client"))]
async fn retire_one(bucket: &impl Bucket, key: &str) -> Result<(), Error> {
    if rules().retirements_marked
        && let Some(mark) = layout::retired_of(key)
    {
        let format = layout::format_for_storage(bucket.ratchet().storage())?;
        mark_retired(bucket, &mark, format).await?;
    }
    bucket::delete(bucket, key).await?;
    Ok(())
}

/// cladefs: whether the host of incarnation `incarnation` was decommissioned, as the bucket of
/// `parent` says: its tombstone there ([`layout::decommissioned`], board 8519). Its decommissioning
/// writes it.
pub async fn decommissioned(
    bucket: &impl Bucket,
    incarnation: u64,
    parent: CellId,
) -> Result<bool, bucket::Refused> {
    let tombstone = layout::decommissioned(layout::ephemeral_bucket(parent), incarnation);
    Ok(bucket::head(bucket, &tombstone).await?.is_some())
}

#[cfg(feature = "full")]
mod full_ops {
    use super::*;

    /// cladefs: retires the reference of the fork of `origin` to `child`, whose head, `found`, names
    /// another origin than the fork's, or none (TASK-395.10): the fork made no cell, and no head will
    /// name it, so that no pass would retire it ([`crate::collector`] retires a reference by the origin
    /// its child's deleted head names). Marked ([`retire`]).
    async fn take_back(
        bucket: &impl Bucket,
        origin: Origin,
        child: CellId,
        found: &Head,
    ) -> Result<(), Error> {
        if rules().references && found.origin() != Some(origin) {
            retire_one(bucket, &layout::reference(origin.parent, origin.at, child)).await?;
        }
        Ok(())
    }

    /// Caller hint for [`recovery::checkpoint_at_with`] during version forks (board 15702).
    #[derive(Clone, Copy)]
    pub enum CheckpointHint<'a> {
        /// Probe the exact checkpoint key and recover+write it if missing.
        Ensure,
        /// Probe the exact checkpoint key; if missing, encode this already-authenticated state
        /// (at `origin.at`) directly instead of re-running recovery.
        State(&'a Arc<State>),
        /// The caller already observed or created `layout::checkpoint(origin.parent, origin.at,
        /// origin.epoch)` in the bucket; once a trusted read of the parent confirms the version is still
        /// live at `(origin.at, origin.epoch)`, the collector retains that checkpoint, so no extra
        /// checkpoint probe is needed.
        Confirmed,
    }

    /// Whether the host of `incarnation` was decommissioned, as the bucket of `child`, or that of
    /// the cell `child` was forked from, says.
    pub async fn incarnation_decommissioned(
        bucket: &impl Bucket,
        incarnation: u64,
        child: CellId,
        origin: Option<Origin>,
    ) -> Result<bool, Error> {
        if decommissioned(bucket, incarnation, child).await? {
            return Ok(true);
        }
        if let Some(origin) = origin
            && layout::ephemeral_bucket(origin.parent) != layout::ephemeral_bucket(child)
            && decommissioned(bucket, incarnation, origin.parent).await?
        {
            return Ok(true);
        }
        Ok(false)
    }

    /// Where an ephemeral cell is: on the host of `incarnation`, in its directory `copy`
    /// ([`Head::copy`]).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct OnHost {
        pub incarnation: u64,
        pub copy: u64,
    }

    impl OnHost {
        /// Whether `head` has its cell here: not in another directory of this host's, which one
        /// that handed it over and got it back has too.
        pub(super) fn has(self, head: &Head) -> bool {
            head.copy == Some(self.copy) && head.ephemeral_owner == Some(self.incarnation)
        }
    }

    /// Creates a standalone ephemeral cell `<child>head` (`PutMode::Create`, `Made::Root`,
    /// `ephemeral_owner: Some(incarnation)`, `end: 0`), with a Dekker barrier against `decommission`.
    /// When `given` is supplied, embeds the cell's wrapped KEK and initial DEK(s) in `<child>head`
    /// so bucket encryption audits and subsequent operations see the tenant's keys from birth
    /// (board 19189).
    pub async fn create_ephemeral(
        bucket: &impl Bucket,
        child: CellId,
        owner: u64,
        kind: crate::cell::Kind,
        on: OnHost,
        given: Option<head::Given>,
    ) -> Result<Head, Error> {
        let incarnation = on.incarnation;
        if incarnation == 0 {
            return Err(Error::Corrupt(format!(
                "cell {child}: ephemeral_owner incarnation must be non-zero"
            )));
        }
        if decommissioned(bucket, incarnation, child).await? {
            return Err(Error::Decommissioned(incarnation));
        }
        let mut head = Head::of(Made::Root, owner);
        head.kind = Some(kind);
        head.ephemeral_owner = Some(incarnation);
        head.copy = Some(on.copy);
        if let Some(given) = given {
            head.keks.extend(given.kek);
            (head.deks, head.inherited) = given.deks.unwrap_or_default();
        }
        let held = head::birth(bucket, child, head).await.map_err(|unwritten| match unwritten {
            head::Unwritten::Changed => Error::IdTaken(child),
            head::Unwritten::Refused(refused) => refused.into(),
            head::Unwritten::Invalid(err) => err,
        })?;
        if decommissioned(bucket, incarnation, child).await? {
            if let Err(err) = delete_ephemeral(bucket, child, on, owner).await {
                log::warn!("cladefs: undoing standalone ephemeral head {child}: {err}");
            }
            return Err(Error::Decommissioned(incarnation));
        }
        Ok(held.head)
    }

    pub async fn fork_ephemeral(
        bucket: &impl Bucket,
        child: CellId,
        version: u64,
        origin: Origin,
        owner: u64,
        kind: crate::cell::Kind,
        (on, keys): (OnHost, Parents<'_>),
    ) -> Result<Head, Error> {
        fork_ephemeral_with(
            bucket,
            child,
            version,
            origin,
            (owner, None),
            kind,
            (on, keys),
            CheckpointHint::Ensure,
        )
        .await
    }

    /// Forks version `version` of `origin` into an ephemeral child cell owned by `incarnation`:
    /// 1. Create `<child>head` with `Made::Forking`, `ephemeral_owner: Some(incarnation)`, and
    ///    the child's wrapped KEK, DEK, and inherited parent DEKs from `inheriting` when supplied
    ///    (board 19189).
    /// 2. Write ONE permanent `<parent>refs/<at>/<child>` reference (never moved or deleted on
    ///    migration).
    /// 3. Verify the parent version via a trusted read and check `decommissioned` (Dekker barrier).
    /// 4. Ensure the parent's checkpoint at `origin.at`.
    /// 5. CAS `<child>head` from `Made::Forking` to `Made::Clone(origin)` with
    ///    `ephemeral_owner: Some(incarnation)` and `end: 0`.
    ///
    /// A fork made before, resumed, keeps the directory its head names: the caller goes by the
    /// head returned.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper takes explicit parameters without an extra wrapper struct"
    )]
    pub async fn fork_ephemeral_with(
        bucket: &impl Bucket,
        child: CellId,
        version: u64,
        origin: Origin,
        (owner, mut inheriting): (u64, Option<&mut crate::keys::Inheriting>),
        kind: crate::cell::Kind,
        (on, keys): (OnHost, Parents<'_>),
        checkpoint: CheckpointHint<'_>,
    ) -> Result<Head, Error> {
        let incarnation = on.incarnation;
        if incarnation == 0 {
            return Err(Error::Corrupt(format!(
                "cell {child}: ephemeral_owner incarnation must be non-zero"
            )));
        }
        if incarnation_decommissioned(bucket, incarnation, child, Some(origin)).await? {
            return Err(Error::Decommissioned(incarnation));
        }
        let cell = origin.parent;
        let crosses = layout::crosses(cell, child.tenant);
        if crosses {
            let parent = crate::states::trusted_waiting(bucket, cell).await?;
            if parent.as_ref().is_some_and(|head| head.shredded) {
                return Err(crate::keys::shredded(cell));
            }
            let named = parent
                .as_ref()
                .and_then(|head| head.version(version))
                .filter(|named| named.at == origin.at && named.epoch == origin.epoch);
            if rules().forks_check_versions && named.is_none() {
                return Err(Error::Deleted);
            }
            if !named.is_some_and(|named| named.shared) {
                return Err(Error::NotShared(cell));
            }
        }
        let made = match rules().forks_pending {
            true => Made::Forking { origin, version },
            false => Made::Clone(origin),
        };
        let mut head = Head::of(made, owner);
        head.kind = Some(kind);
        head.ephemeral_owner = Some(incarnation);
        head.copy = Some(on.copy);
        // Spend the child's keys before writing `<child>head`: a revoked ring makes nothing
        // (board 14744, board 19189).
        if let Some(inheriting) = &inheriting {
            let given = inheriting.spend()?;
            head.keks.extend(given.kek);
            (head.deks, head.inherited) = given.deks.unwrap_or_default();
        }
        let mut left_keks = Vec::new();
        let (making, left) = change_leaving(bucket, child, Start::Create, |found| match found {
            None => {
                left_keks.clone_from(&head.keks);
                Ok(Step::Write(head.clone(), true))
            }
            Some(found) if !found.is_child_of(owner) => Err(Error::IdTaken(child)),
            Some(found) if found.deleted() => Err(Error::Deleted),
            Some(found) => {
                left_keks.clone_from(&found.keks);
                let forking = found.forking().is_some();
                Ok(Step::Stop(forking))
            }
        })
        .await?;
        if let Some(inheriting) = inheriting.as_deref_mut() {
            inheriting.left(&left_keks);
        }
        if rules().references
            && let Err(error) = refer(bucket, origin, child, owner).await
        {
            if let Err(err) = delete_ephemeral(bucket, child, on, owner).await {
                log::warn!("cladefs: undoing ephemeral fork {child}: {err}");
            }
            return Err(error);
        }
        failpoint!("ephemeral::referred");
        let mut parent_head = None;
        let (decomm, trusted) = futures::join!(
            incarnation_decommissioned(bucket, incarnation, child, Some(origin)),
            crate::states::trusted_waiting(bucket, cell),
        );
        let refused = match decomm {
            Err(error) => Some(error),
            Ok(true) => Some(Error::Decommissioned(incarnation)),
            Ok(false) => match trusted {
                Err(error) => Some(error),
                Ok(Some(head)) if head.shredded => Some(crate::keys::shredded(cell)),
                Ok(head) => {
                    let named = head.as_ref().and_then(|head| head.version(version));
                    match named.filter(|named| named.at == origin.at && named.epoch == origin.epoch)
                    {
                        None if rules().forks_check_versions => Some(Error::Deleted),
                        Some(named) if crosses && !named.shared => Some(Error::NotShared(cell)),
                        _ => {
                            parent_head = head;
                            None
                        }
                    }
                }
            },
        };
        let refused = match refused {
            None => match checkpoint {
                CheckpointHint::Confirmed if parent_head.is_some() => None,
                CheckpointHint::State(state) => recovery::checkpoint_at_with(
                    bucket,
                    cell,
                    origin.at,
                    keys,
                    parent_head.as_ref(),
                    Some(state),
                )
                .await
                .err(),
                CheckpointHint::Ensure | CheckpointHint::Confirmed => recovery::checkpoint_at_with(
                    bucket,
                    cell,
                    origin.at,
                    keys,
                    parent_head.as_ref(),
                    None,
                )
                .await
                .err(),
            },
            refused => refused,
        };
        if let Some(error) = refused {
            // End our unfinished `Made::Forking` head so GC retires the reference with a mark.
            if let Err(err) = delete_ephemeral(bucket, child, on, owner).await {
                log::warn!("cladefs: undoing ephemeral fork {child}: {err}");
            }
            return Err(error);
        }
        if !making {
            return left.head()?.ok_or(Error::NoCell);
        }
        let (_, left) = change_leaving(bucket, child, Start::Found(left), |found| match found {
            None => Err(Error::NoCell),
            Some(found) if found.deleted() => Err(Error::Deleted),
            Some(found @ Head { made: Made::Forking { origin, .. }, .. })
                if found.ephemeral_owner == Some(incarnation) =>
            {
                let clone = Head { made: Made::Clone(origin), ..found };
                Ok(Step::Write(clone, ()))
            }
            Some(found) if found.ephemeral_owner == Some(incarnation) => Ok(Step::Stop(())),
            Some(_) => Err(Error::Stale),
        })
        .await?;
        left.head()?.ok_or(Error::NoCell)
    }

    /// Ends an ephemeral cell `<child>head` via ONE CAS to `Head::FINAL`
    /// iff it is currently owned by `incarnation`.
    pub async fn delete_ephemeral(
        bucket: &impl Bucket,
        child: CellId,
        on: OnHost,
        holder: u64,
    ) -> Result<bool, Error> {
        if on.incarnation == 0 {
            return Err(Error::Corrupt(format!(
                "cell {child}: delete_ephemeral incarnation must be non-zero"
            )));
        }
        let deleted = change(bucket, child, Start::Read, |found| match found {
            None => Ok(Step::Stop(false)),
            Some(found) if found.deleted() => Ok(Step::Stop(true)),
            Some(found) if on.has(&found) && found.end == 0 => {
                Ok(Step::Write(ended(found, holder), true))
            }
            Some(_) => Err(Error::Stale),
        })
        .await?;
        if deleted {
            failpoint!("lifecycle::head_ended");
        }
        Ok(deleted)
    }

    /// Retires an ephemeral cell `<child>head` whose creation was cut short on this disk before
    /// anyone was told its ID: matches the directory's unique `copy` ID rather than the current
    /// boot's `boot_id`, because a daemon restarted after a crash mints a fresh `boot_id` while
    /// still owning the unmade local directory on disk. Any handover changes `head.copy` to a
    /// freshly drawn ID, so a matching `head.copy == Some(copy)` with `ephemeral_owner.is_some()`
    /// and `end == 0` can only be this unmade directory's abandoned head.
    pub async fn delete_unmade_ephemeral(
        bucket: &impl Bucket,
        child: CellId,
        copy: u64,
        holder: u64,
    ) -> Result<bool, Error> {
        let deleted = change(bucket, child, Start::Read, |found| match found {
            None => Ok(Step::Stop(false)),
            Some(found) if found.deleted() => Ok(Step::Stop(true)),
            Some(found)
                if found.ephemeral_owner.is_some()
                    && found.copy == Some(copy)
                    && found.end == 0
                    && found.swaps == 0 =>
            {
                Ok(Step::Write(ended(found, holder), true))
            }
            Some(_) => Err(Error::Stale),
        })
        .await?;
        if deleted {
            failpoint!("lifecycle::head_ended");
        }
        Ok(deleted)
    }

    /// cladefs: the numbers of the buckets whose tombstones tell of an ephemeral cell's host
    /// ([`layout::ephemeral_bucket`]): this bucket's own identity number (if formatted) and
    /// [`crate::identity::NAMED`].
    pub async fn ephemeral_buckets(bucket: &impl Bucket) -> Result<BTreeSet<u16>, Error> {
        let mut numbers = BTreeSet::from([crate::identity::NAMED]);
        numbers.extend(crate::identity::get(bucket).await?.map(|identity| identity.number));
        Ok(numbers)
    }

    /// How many cells' heads [`ephemeral_hosts`] reads at once.
    const HEADS_AT_ONCE: usize = 64;

    /// cladefs: every incarnation of a host that a cell's head in `bucket` names, and how many do:
    /// that of the ephemeral cells it holds (board 8521). One listing a tenant, and one GET a cell,
    /// of its taking record alone: an operator's look. A cell of a format this build doesn't read, of a build before it, names
    /// none it can say.
    pub async fn ephemeral_hosts(bucket: &impl Bucket) -> Result<BTreeMap<u64, u64>, Error> {
        let heads = crate::cell::listed(bucket).map(|cell| async move {
            match head::live_record(bucket, cell?).await {
                Ok(head) => Ok(head),
                Err(Error::Format { cell, format }) => {
                    log::warn!("cladefs: {cell}: of format {format}, its host not looked for");
                    Ok(None)
                }
                Err(err) => Err(err),
            }
        });
        let mut heads = std::pin::pin!(heads.buffer_unordered(HEADS_AT_ONCE));
        let mut hosts = BTreeMap::new();
        while let Some(head) = heads.next().await {
            let Some(head) = head? else { continue };
            let Some(holds) = head.ephemeral_owner else { continue };
            *hosts.entry(holds).or_default() += 1;
        }
        Ok(hosts)
    }

    /// cladefs: every incarnation of a host decommissioned in the buckets numbered `buckets`, by
    /// their tombstones ([`layout::decommissioned`], board 8521). One listing a bucket.
    pub async fn decommissioned_hosts(
        bucket: &impl Bucket,
        buckets: &BTreeSet<u16>,
    ) -> Result<BTreeSet<u64>, bucket::Refused> {
        let mut hosts = BTreeSet::new();
        for &number in buckets {
            let listed = bucket::list(bucket, &layout::ephemeral_hosts(number)).await?;
            hosts.extend(
                (listed.iter())
                    .filter_map(|meta| layout::decommissioned_of(&meta.key))
                    .map(|(_, incarnation)| incarnation),
            );
        }
        Ok(hosts)
    }

    /// cladefs: decommissions the host of incarnation `incarnation`, gone for good, its disk lost
    /// (doc-25, TASK-698.3; spec_models::ephemeral), in `buckets` ([`ephemeral_buckets`], board
    /// 8517): its tombstone written in each ([`layout::decommissioned`], board 8519), so that no
    /// host of it makes a cell there from then on, and the collector ends the heads of its
    /// ephemeral cells (board 15005).
    pub async fn decommission(
        bucket: &impl Bucket,
        buckets: &BTreeSet<u16>,
        incarnation: u64,
    ) -> Result<(), Error> {
        for &number in buckets {
            bucket::create(bucket, &layout::decommissioned(number, incarnation), Vec::new())
                .await?;
        }
        Ok(())
    }

    /// cladefs: the longest a fork's record is held back by BUGGIFY ([`fork_version_keyed`]): past
    /// a pass of the collector or two.
    #[cfg(feature = "full")]
    const FORK_HOLD: std::time::Duration = std::time::Duration::from_secs(4);

    /// cladefs: a restore of the version `version` of the cell `origin` names, at the segment it
    /// names, to `child`, whose owner is `owner` (doc-18, TASK-476): the child's head made, being
    /// made ([`Made::Forking`]), then its reference to its origin, then the cell's head read, which
    /// must name the version there ([`Error::Deleted`] otherwise, the version dropped or the cell
    /// deleted), shared if `child` is of another tenant's cell ([`Error::NotShared`]), then the fork
    /// made, a clone ([`Made::Clone`]). Forked again, its head being made, it resumes the fork. For
    /// a child of another cell than the cell's, the cell's checkpoint at the version's segment too,
    /// before the fork is made, made if none is there, sealed under `keys`
    /// (`recovery::checkpoint_at`): the child's recovery reads its parent across cells by that key
    /// alone, and only the first restore into another cell writes it.
    pub async fn fork_version(
        bucket: &impl Bucket,
        child: CellId,
        version: u64,
        origin: Origin,
        owner: u64,
        keys: Parents<'_>,
    ) -> Result<(), Error> {
        fork_version_keyed(bucket, child, version, origin, (owner, None), keys).await.map(drop)
    }

    /// cladefs: [`fork_version`], the child's head made with `inheriting`, if any: a KEK for the
    /// child's cell, its first DEK and those it inherits, rewrapped under that KEK
    /// ([`crate::keys::Inheriting::spend`], TASK-411.4), so that its first taking gives it none.
    pub async fn fork_version_keyed(
        bucket: &impl Bucket,
        child: CellId,
        version: u64,
        origin: Origin,
        (owner, inheriting): (u64, Option<&mut crate::keys::Inheriting>),
        keys: Parents<'_>,
    ) -> Result<(), Error> {
        fork_version_keyed_with(
            bucket,
            child,
            version,
            origin,
            (owner, inheriting),
            keys,
            CheckpointHint::Ensure,
        )
        .await
    }

    /// Like [`fork_version_keyed`], using `checkpoint` to reuse the already-fetched parent head
    /// and authenticated state (or skip redundant probes once confirmed) in [`finish_fork`]
    /// (board 15702).
    pub async fn fork_version_keyed_with(
        bucket: &impl Bucket,
        child: CellId,
        version: u64,
        origin: Origin,
        (owner, inheriting): (u64, Option<&mut crate::keys::Inheriting>),
        keys: Parents<'_>,
        checkpoint: CheckpointHint<'_>,
    ) -> Result<(), Error> {
        let made = match rules().forks_pending {
            true => Made::Forking { origin, version },
            false => Made::Clone(origin),
        };
        let head = Head::of(made, owner);
        let forking = (child, version, origin, head);
        fork_version_from(bucket, forking, inheriting, keys, checkpoint, Start::Create)
            .await
            .map(drop)
    }

    /// cladefs: raises `cell`'s bucket head placement token to at least `token` (doc-33, boards
    /// 16432, 16433, review 859 findings 5027, 5028): one conditional CAS if the record exists
    /// with a lower token (fencing any lower-token holder rather than returning [`Error::Fenced`]
    /// when another writer changed `(epoch, holder)`), zero writes if it already carries
    /// `>= token`, [`Error::Deleted`] if deleted, [`Error::NoCell`] if absent. When `hint` is
    /// provided, starts from its read (avoiding an extra GET on a warm taking) and retries on ETag
    /// mismatch; returns `(held, same_holder)` where `same_holder` is `true` only when `hint` was
    /// provided and the resulting head still carries `hint`'s `(epoch, holder)`.
    ///
    /// When `copy` is supplied, `found.copy` is preserved only if the placement keeps our cached
    /// taking (`same`) or names the same local directory (`found.copy == copy`); a foreign
    /// placement fencing another host's directory clears `copy` so the old host stops treating its
    /// directory as live.
    pub async fn place_token(
        bucket: &impl Bucket,
        cell: CellId,
        hint: Option<head::Held>,
        copy: Option<u64>,
        token: u64,
    ) -> Result<(head::Held, bool), Error> {
        let expected = hint.as_ref().map(|h| (h.head.epoch, h.head.holder));
        let mut start = match hint {
            Some(held) => Start::Found(held.read()),
            None => Start::ReadRecord,
        };
        let mut record_only = matches!(start, Start::ReadRecord);
        let left = loop {
            enum Outcome {
                Done,
                NeedStateRead,
            }
            let (outcome, left) = change_leaving(bucket, cell, start, |found| match found {
                None => Err(Error::NoCell),
                Some(found) if found.deleted() => Err(Error::Deleted),
                Some(found) if found.token >= token => Ok(Step::Stop(Outcome::Done)),
                Some(found) => {
                    // Keep `(epoch, holder)` only when raising our own cached taking (`hint`) or
                    // an unclaimed head (`epoch == 0`). For a foreign holder (`epoch > 0 &&
                    // !same`), use takeover semantics: advance `epoch` by 1 and rotate `holder`
                    // while leaving `opened` unchanged so both the fenced writer's GET-only
                    // `acknowledge()` fails with `Fenced` (review 862 finding 5062) AND readers
                    // see `mid_take() == true` (`trusted() == false`), never acting on
                    // any late state written by the fenced writer until the next claim opens its
                    // epoch (review 866 finding 5090).
                    let same = expected == Some((found.epoch, found.holder));
                    let (epoch, holder, open_host) = if same || found.epoch == 0 {
                        (found.epoch, found.holder, found.open_host)
                    } else {
                        if found.opened_epoch().is_none() {
                            if record_only {
                                // A cell whose record has `opened == None` after an external epoch state landed needs a state-aware
                                // `Start::Read` before declaring the record corrupt (review 869
                                // finding 5099).
                                return Ok(Step::Stop(Outcome::NeedStateRead));
                            }
                            return Err(Error::Corrupt(format!(
                                "{cell}: a record of epoch {} naming no epoch opened, nor any \
                                 state",
                                found.epoch
                            )));
                        }
                        let next_epoch =
                            found.epoch.checked_add(1).filter(|&e| e < Head::FINAL).ok_or_else(
                                || Error::Corrupt(format!("{cell}: head epoch exhausted")),
                            )?;
                        let next_holder = bucket.random_u64();
                        let next_holder = if next_holder == found.holder {
                            found.holder.wrapping_add(1)
                        } else {
                            next_holder
                        };
                        (next_epoch, next_holder, None)
                    };
                    let copy = if same || found.copy == copy { found.copy } else { None };
                    Ok(Step::Write(
                        Head { epoch, token, holder, copy, open_host, ..found },
                        Outcome::Done,
                    ))
                }
            })
            .await?;
            match outcome {
                Outcome::Done => break left,
                Outcome::NeedStateRead => {
                    start = Start::Read;
                    record_only = false;
                }
            }
        };
        let held = left.into_held()?.ok_or(Error::NoCell)?;
        let same_holder =
            expected.is_some_and(|(e, h)| held.head.epoch == e && held.head.holder == h);
        Ok((held, same_holder))
    }

    /// [`fork_version_keyed_with`] of `head`, the child's head as created, given its keys by
    /// `inheriting` if any: returns the child's head as the fork left it. The child's head created
    /// from `start` ([`Start::Create`]).
    async fn fork_version_from(
        bucket: &impl Bucket,
        (child, version, origin, mut head): (CellId, u64, Origin, Head),
        mut inheriting: Option<&mut crate::keys::Inheriting>,
        keys: Parents<'_>,
        checkpoint: CheckpointHint<'_>,
        start: Start<Read>,
    ) -> Result<Read, Error> {
        let owner = head.owner;
        failpoint!("version::record");
        // cladefs: BUGGIFY (board 14567, doc-24): the record made long after its caller looked the
        // version up, as a slow network or a paused process makes it, so that the version is
        // dropped, and a pass of the collector deletes what it alone kept, before the child's
        // record lands (the rule `forks_check_versions` exists for it).
        #[cfg(feature = "full")]
        if crate::buggify!(0.3) {
            crate::buggify::hold(FORK_HOLD).await;
        }
        // cladefs: before creating a child head (which would embed parent DEKs wrapped under the
        // child's KEK), verify that a cross-tenant fork targets an existing, unshredded, shared
        // version (TASK-544, board 2484). Same-tenant forks still write `Made::Forking` before reading
        // the parent head so they linearize with concurrent `drop_versions` (doc-18); `finish_fork`
        // re-checks after the head and reference land.
        let crosses = layout::crosses(origin.parent, child.tenant);
        if crosses {
            // cladefs: a trusted read (doc-33): a late share of a writer taken over, never
            // counted, authorises no child of another tenant's.
            let parent = crate::states::trusted_waiting(bucket, origin.parent).await?;
            if parent.as_ref().is_some_and(|head| head.shredded) {
                return Err(crate::keys::shredded(origin.parent));
            }
            let named = parent
                .as_ref()
                .and_then(|head| head.version(version))
                .filter(|named| named.at == origin.at && named.epoch == origin.epoch);
            if rules().forks_check_versions && named.is_none() {
                return Err(Error::Deleted);
            }
            if !named.is_some_and(|named| named.shared) {
                return Err(Error::NotShared(origin.parent));
            }
        }
        // The child's head, with its keys, before anything of the fork is made: a refusal of them
        // makes nothing (board 14744).
        if let Some(inheriting) = &inheriting {
            let given = inheriting.spend()?;
            head.keks.extend(given.kek);
            (head.deks, head.inherited) = given.deks.unwrap_or_default();
        }
        let refers = rules().references && rules().clones_refer_first;
        // Without the rule, as a test shows it needed: the reference before the head.
        let refers_first = refers && !rules().clones_record_first;
        if refers_first {
            refer(bucket, origin, child, owner).await?;
            failpoint!("version::referred");
        }
        // A head found that refused the fork.
        let mut refused = None;
        // The KEKs of the child's head as the fork leaves it: its own write's, or, resumed, an
        // earlier attempt's, made under another KEK of the pool's (board 14773).
        let mut left_keks = Vec::new();
        let making = change_leaving(bucket, child, start, |found| match found {
            None => {
                left_keks.clone_from(&head.keks);
                Ok(Step::Write(head.clone(), true))
            }
            // Another's, deleted or not: its ID taken, as a read of the head before found.
            Some(found) if !found.is_child_of(head.owner) => {
                refused = Some(found);
                Err(Error::IdTaken(child))
            }
            // Ours, given up on, its version dropped.
            Some(found) if found.deleted() => {
                refused = Some(found);
                Err(Error::Deleted)
            }
            Some(found) => {
                left_keks.clone_from(&found.keks);
                let forking = found.forking().is_some();
                Ok(Step::Stop(forking))
            }
        })
        .await;
        if let Some(found) = refused.filter(|_| refers_first) {
            take_back(bucket, origin, child, &found).await?;
        }
        let (making, left) = making?;
        if let Some(inheriting) = inheriting.as_deref_mut() {
            inheriting.left(&left_keks);
        }
        let mut left = left;
        if making {
            failpoint!("version::recorded");
            // cladefs: BUGGIFY (board 17659): the rest of the fork long after its child's head
            // landed being made, as its parent's take mid-way holds a local fork's (board 17464),
            // so that its host's death, or a drain that times out on it, lands with its child's
            // head being made: the child's next opening, on its host's next daemon, finishes it.
            #[cfg(feature = "full")]
            if crate::buggify!(0.3) {
                crate::buggify::hold(FORK_HOLD).await;
            }
            if refers && !refers_first {
                refer(bucket, origin, child, owner).await?;
                failpoint!("version::referred");
            }
            let start = Start::Found(left);
            left = finish_fork(bucket, child, version, origin, keys, start, checkpoint).await?;
        }
        // Without the rule, as a test shows it needed: once made.
        if rules().references && !rules().clones_refer_first {
            refer(bucket, origin, child, owner).await?;
        }
        Ok(left)
    }

    /// The fork being made of the version `version`, of `origin`, to `child`, made, the child's head's
    /// update starting from `start`: the head as its create left it, a read less, its update
    /// conditional on that version as on one a read found, so that its deletion or its giving up since
    /// makes it read the head anew. The version's cell's head read first, and for a child of another
    /// cell, the cell's checkpoint at the version made, sealed under `keys` (TASK-476).
    async fn finish_fork(
        bucket: &impl Bucket,
        child: CellId,
        version: u64,
        origin: Origin,
        keys: Parents<'_>,
        start: Start<Read>,
        checkpoint: CheckpointHint<'_>,
    ) -> Result<Read, Error> {
        let cell = origin.parent;
        // Into another tenant's cell, a version of the default tenant's, or one shared.
        let crosses = layout::crosses(cell, child.tenant);
        let mut parent_head = None;
        // A protected reader can keep the bytes available even after an
        // invalid fork. Record the trusted observation in simulation so we
        // can also check the permission to make the child at publication.
        #[cfg(madsim)]
        let mut authorized = false;
        if rules().forks_check_versions || crosses || cfg!(madsim) {
            // cladefs: a trusted read (doc-33): the version named by the cell's history, not by a
            // late state of a writer taken over.
            let head = crate::states::trusted_waiting(bucket, cell).await?;
            // cladefs: a shredded cell's versions can never be forked into new cells, even on a host
            // that was never told of the shred (TASK-545, board 2486, board 2704).
            if head.as_ref().is_some_and(|head| head.shredded) {
                return Err(crate::keys::shredded(cell));
            }
            let named = head.as_ref().and_then(|head| head.version(version));
            let named = named.filter(|named| named.at == origin.at && named.epoch == origin.epoch);
            if rules().forks_check_versions && named.is_none() {
                return Err(Error::Deleted);
            }
            if crosses && !named.is_some_and(|named| named.shared) {
                return Err(Error::NotShared(cell));
            }
            #[cfg(madsim)]
            {
                authorized = named.is_some();
            }
            parent_head = head;
        }
        if cell != child
            && !(matches!(checkpoint, CheckpointHint::Confirmed) && parent_head.is_some())
        {
            let known_state = match checkpoint {
                CheckpointHint::State(state) => Some(state),
                CheckpointHint::Ensure | CheckpointHint::Confirmed => None,
            };
            match recovery::checkpoint_at_with(
                bucket,
                cell,
                origin.at,
                keys,
                parent_head.as_ref(),
                known_state,
            )
            .await
            {
                Ok(()) => {}
                // cladefs: given up on meanwhile ([`abandon`]), its maker slow, and its version
                // dropped: nothing keeps what it would read, which the collector may have deleted
                // since, its cell's writer relocating out of it (doc-27). Failed as the fork given up
                // on is, not as the version's state lost.
                // Only so: given up on, and its version no longer named, else what it reads is kept
                // (the verifying review of d33a6c360).
                Err(lost @ Error::Lost(_)) => {
                    let given_up =
                        head::get(bucket, child).await?.is_none_or(|head| head.deleted());
                    let parent = crate::states::trusted_waiting(bucket, cell).await?;
                    let named = parent.as_ref().and_then(|head| head.version(version)).is_some();
                    return Err(if given_up && !named { Error::Deleted } else { lost });
                }
                Err(error) => return Err(error),
            }
        }
        failpoint!("version::checked");
        let parent_kind = parent_head.as_ref().and_then(|head| head.kind);
        // Conditional, against its being deleted, or given up on ([`abandon`]). A head's bytes
        // repeat only for the same change, which is then made.
        let (made, left) = change_leaving(bucket, child, start, |found| match found {
            None => Err(Error::NoCell),
            Some(found) if found.deleted() => Err(Error::Deleted),
            Some(found @ Head { made: Made::Forking { origin, .. }, .. }) => {
                let kind = found.kind.or(parent_kind);
                let clone = Head { made: Made::Clone(origin), kind, ..found };
                Ok(Step::Write(clone, true))
            }
            Some(_) => Ok(Step::Stop(false)),
        })
        .await?;
        if made {
            #[cfg(madsim)]
            if !authorized {
                crate::buggify::violated(|| {
                    format!("{child} made from dropped version {version} of {cell}")
                });
            }
            failpoint!("version::made");
        }
        Ok(left)
    }
}

#[cfg(feature = "full")]
pub use full_ops::{
    CheckpointHint, OnHost, create_ephemeral, decommission, decommissioned_hosts, delete_ephemeral,
    delete_unmade_ephemeral, ephemeral_buckets, ephemeral_hosts, fork_ephemeral,
    fork_ephemeral_with, fork_version, fork_version_keyed, fork_version_keyed_with,
    incarnation_decommissioned, place_token,
};

/// Gives up on `child`, a fork being made of a version that was deleted ([`Made::Forking`]), so
/// that nothing keeps what it names, unless the fork was made first: returns its head as it then
/// stands. Its fork, which fails then, wrote nothing: a cell that holds nothing and that nothing
/// relies on, what it names perhaps gone, which recovering it would stop the collector on.
pub(crate) async fn abandon(bucket: &impl Bucket, child: CellId) -> Result<Head, Error> {
    change(bucket, child, Start::Read, |found| match found {
        None => Err(Error::NoCell),
        Some(found) if found.deleted() || found.forking().is_none() => Ok(Step::Stop(found)),
        Some(found) => {
            let holder = found.holder;
            let abandoned = ended(found, holder);
            Ok(Step::Write(abandoned.clone(), abandoned))
        }
    })
    .await
}

/// Ends `cell`'s ephemeral head conditional on the exact pre-check
/// `version` observed before consulting `decommissioned`.
/// Returns `Ok(None)` if `<cell>head` changed concurrently (caller must re-read).
pub(crate) async fn abandon_ephemeral_at(
    bucket: &impl Bucket,
    cell: CellId,
    observed: &Head,
    version: &bucket::Version,
) -> Result<Option<Head>, Error> {
    let found = head::Read::from_observed(version.clone(), observed.clone());
    let abandoned = ended(observed.clone(), observed.holder);
    match head::write(bucket, cell, &found, abandoned).await {
        Ok(held) => Ok(Some(held.head)),
        Err(head::Unwritten::Changed) => Ok(None),
        Err(head::Unwritten::Refused(refused)) => Err(refused.into()),
        Err(head::Unwritten::Invalid(err)) => Err(err),
    }
}

/// Preview of `ended(head)` for dry-run collector surveys (`Writes::None`).
pub(crate) fn ended_ephemeral_preview(head: &Head) -> Head {
    ended(head.clone(), head.holder)
}

/// `head`, ended: its final epoch, which no writer takes, as `holder` ended it. What it names, it
/// keeps: the head the collector recovers the cell from, which nothing swaps after, so that every
/// deletion of the cell finds the same forks (TASK-183); but its versions, which go with the cell
/// (doc-18, TASK-476), and for a `Made::Forking` head that never became a clone, its DEKs and
/// inherited DEKs (TASK-544, board 2484).
fn ended(mut head: Head, holder: u64) -> Head {
    if head.ephemeral_owner.is_some()
        && let crate::record::Made::Clone(origin) = head.made
    {
        head.made = crate::record::Made::Forking { origin, version: 0 };
    }
    let (deks, inherited) = match head.forking() {
        Some(_) => (Vec::new(), Vec::new()),
        None => (head.deks, head.inherited),
    };
    Head {
        epoch: Head::FINAL,
        holder,
        token: u64::MAX,
        versions: Vec::new(),
        deks,
        inherited,
        ephemeral_owner: None,
        copy: None,
        wal_peer: None,
        open_host: None,
        ..head
    }
}

/// Deletes `cell`, as `holder`, of the placement whose fencing token is `token`: one swap of its
/// head to its final epoch, which no writer takes again, the one it has stopping at its next swap,
/// and the collector reclaims what no other cell inherited from it. Deleting it again does
/// nothing, though the collector reclaimed that since. A cell with no head, a fork's child before
/// its head or no cell, gets one deleted from the first ([`Made::Own`]), its owner the deletion's,
/// which no other's is. Fails for a cell a later placement took, whose token is higher
/// ([`Error::Stale`]), leaving it as it was: a placement cut off deletes no cell from under the one
/// after it (TASK-45.1).
#[cfg(feature = "full")]
pub async fn delete(
    bucket: &impl Bucket,
    cell: CellId,
    holder: u64,
    token: u64,
) -> Result<(), Error> {
    let none = ended(Head::of(Made::Own, holder), holder);
    delete_if(bucket, cell, (holder, token), none, |_| true).await.map(drop)
}

/// cladefs: operator force-deletion of `cell` (used by `cladefs-gc --delete-cell`, board 15127,
/// review 243 finding 1273): bypasses the guards of fencing tokens and of ephemeral cells, so that one
/// whose host's disk is lost can always be reaped.
#[cfg(feature = "full")]
pub async fn force_delete(bucket: &impl Bucket, cell: CellId, holder: u64) -> Result<(), Error> {
    let none = ended(Head::of(Made::Own, holder), holder);
    change(bucket, cell, Start::Read, |found| match found {
        None => Ok(Step::Write(none.clone(), ())),
        Some(found) if found.deleted() => Ok(Step::Stop(())),
        Some(found) => Ok(Step::Write(ended(found, holder), ())),
    })
    .await?;
    failpoint!("lifecycle::head_ended");
    Ok(())
}

/// Expected bucket head state an abandoned unmade directory is permitted to retire via
/// [`delete_unmade_child`] (board 15718, review 439 #2793, review 444 #2812/#2813).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmadeHead {
    /// Newly minted root or forked child whose creator published an untaken head (`epoch == 0`)
    /// and has not yet taken it: refuses any head taken by any writer (`epoch > 0`), committed to
    /// (`end > 0`), checkpointed, versioned, or naming a WAL's backup peer.
    Untaken,
    /// Newly created head (root or fork) that is either still untaken (`epoch == 0, end == 0`) or
    /// taken solely by this creator's pre-persisted `holder` (`epoch == 1, head.holder == holder`),
    /// whatever it wrote since, its versions among it (review 1886 #7469): refuses any head taken by
    /// another writer even under the same host fencing token (review 439 #2793, review 444
    /// #2812/#2813).
    OwnedBy { holder: u64 },
}

fn unmade_head_matches(found: &Head, expected: UnmadeHead) -> bool {
    let untaken = found.epoch == 0
        && found.end == 0
        && found.checkpoint.is_none()
        && found.versions.is_empty()
        && found.wal_peer.is_none();
    match expected {
        UnmadeHead::Untaken => untaken,
        UnmadeHead::OwnedBy { holder } => {
            untaken || (holder != 0 && found.epoch == 1 && found.holder == holder)
        }
    }
}

/// cladefs: ends an unmade newly-minted/forked bucket child's head if it currently exists, is live,
/// and still matches `expected`, returning `true` if this call transitioned it to deleted
/// (`Head::FINAL`). Never creates a head for a missing cell and — unlike [`delete_existing`]
/// (which is used for tenant reaping) — refuses an ephemeral cell's head, and one taken by
/// another writer (`!unmade_head_matches`) with [`Error::Stale`] (board 15718, review 439 #2793).
/// `token` fences only a head nobody took: one taken names its holder.
pub async fn delete_unmade_child(
    bucket: &impl Bucket,
    cell: CellId,
    holder: u64,
    token: u64,
    expected: UnmadeHead,
) -> Result<bool, Error> {
    let deleted = change(bucket, cell, Start::Read, |found| match found {
        None => Ok(Step::Stop(false)),
        Some(found) if found.deleted() => Ok(Step::Stop(false)),
        Some(found) if found.ephemeral_owner.is_some() => Err(Error::Stale),
        Some(found) if !unmade_head_matches(&found, expected) => Err(Error::Stale),
        // One this making took is its own whatever its token, which its directory may not say yet:
        // whoever took or placed it since drew another holder.
        Some(found) if rules().delete_tokens && found.epoch == 0 && found.token > token => {
            Err(Error::Stale)
        }
        Some(found) => Ok(Step::Write(ended(found, holder), true)),
    })
    .await?;
    if deleted {
        failpoint!("lifecycle::head_ended");
    }
    Ok(deleted)
}

/// cladefs: ends `cell`'s head if it currently exists and is live, returning `true` if this call
/// transitioned it to deleted (`Head::FINAL`). Never creates a head for a missing cell (board
/// 8511), making it safe for collector-driven tenant reaping and `--delete-tenant`.
pub async fn delete_existing(
    bucket: &impl Bucket,
    cell: CellId,
    holder: u64,
    token: u64,
) -> Result<bool, Error> {
    let deleted = change(bucket, cell, Start::Read, |found| match found {
        None => Ok(Step::Stop(false)),
        Some(found) if found.deleted() => Ok(Step::Stop(false)),
        Some(found) if rules().delete_tokens && found.token > token => Err(Error::Stale),
        Some(found) => Ok(Step::Write(ended(found, holder), true)),
    })
    .await?;
    if deleted {
        failpoint!("lifecycle::head_ended");
    }
    Ok(deleted)
}

/// Deletes `cell` as [`delete`] does, if `ours` says its head is one to delete, one with none
/// getting `none`, ended: returns whether it is deleted, now or before, whoever's; `false` for a
/// head left as it is.
#[cfg(feature = "full")]
async fn delete_if(
    bucket: &impl Bucket,
    cell: CellId,
    (holder, token): (u64, u64),
    none: Head,
    ours: impl Fn(&Head) -> bool,
) -> Result<bool, Error> {
    // The record alone read: what decides, and what the CAS writes (doc-33, Cells made off the
    // bucket path: "DeleteCell is one CAS"), a closed cell's deletion two round trips.
    let deleted = change(bucket, cell, Start::ReadRecord, |found| match found {
        None => Ok(Step::Write(none.clone(), true)),
        Some(found) if found.deleted() => Ok(Step::Stop(true)),
        Some(found) if !ours(&found) => Ok(Step::Stop(false)),
        Some(found) if found.ephemeral_owner.is_some() => Err(Error::Stale),
        Some(found) if rules().delete_tokens && found.token > token => Err(Error::Stale),
        Some(found) => Ok(Step::Write(ended(found, holder), true)),
    })
    .await?;
    failpoint!("lifecycle::head_ended");
    Ok(deleted)
}

/// A taking of a cell, as the head it left says it.
#[cfg(feature = "full")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taken {
    /// The epoch it began.
    pub epoch: u64,
    /// Its holder, no other taking's.
    pub holder: u64,
}

#[cfg(feature = "full")]
impl Taken {
    /// Whether `found` is as this taking left it, or a write of its holder's since.
    pub fn left(&self, found: &Head) -> bool {
        (found.epoch, found.holder) == (self.epoch, self.holder)
    }
}

/// A making of a new cell on a host, as the head it left may say it ([`delete_untold`]).
#[cfg(feature = "full")]
#[derive(Clone, Copy, Debug)]
pub struct Maker<'a> {
    /// The host and directory of the making, which an ephemeral cell's head names.
    pub on: OnHost,
    /// The latest placement it was at, by its fencing token.
    pub token: u64,
    /// The takings it holds the cell by, if it got as far, each going on from the one before it:
    /// none once another host took the cell, whose commits a later taking of its own would hold.
    pub takings: &'a [Taken],
}

#[cfg(feature = "full")]
impl Maker<'_> {
    /// Whether `found` is as the making left it: of an ephemeral cell in its directory on its host;
    /// or of a persistent one that it took last, or that nobody took nor placed later. Another host
    /// may find the ID in the bucket and take the cell, at whatever placement, which the head's
    /// holder says.
    fn left(&self, found: &Head) -> bool {
        match found.ephemeral_owner {
            Some(_) => self.on.has(found),
            None => {
                let ours = found.epoch == 0 || self.takings.iter().any(|own| own.left(found));
                ours && found.token <= self.token
            }
        }
    }
}

/// cladefs: ends, as `holder`, the head of `cell`, a new one whose making, `maker`'s, failed, and
/// whose ID nobody was told; one with none gets one ended from the first, so that a creation landing
/// late finds it so, as in [`delete`]. Only a head as the making left it, though ([`Maker`]).
/// Returns whether it is ended, now or before: `false` for one left as it is.
#[cfg(feature = "full")]
pub async fn delete_untold(
    bucket: &impl Bucket,
    cell: CellId,
    holder: u64,
    maker: Maker<'_>,
) -> Result<bool, Error> {
    let none = ended(Head::of(Made::Own, holder), holder);
    let ended = change(bucket, cell, Start::ReadRecord, |found| match found {
        None => Ok(Step::Write(none.clone(), true)),
        Some(found) if found.deleted() => Ok(Step::Stop(true)),
        Some(found) if !maker.left(&found) => Ok(Step::Stop(false)),
        Some(found) => Ok(Step::Write(ended(found, holder), true)),
    })
    .await?;
    if ended {
        failpoint!("lifecycle::head_ended");
    }
    Ok(ended)
}

/// Deletes `child`, the child of a fork of a version, as [`delete`] does, but only if its cell is
/// the one the fork made: its head names the fork's `owner`, or it has none yet, which gets one
/// deleted from the first, for good, so that a create of its head landing late, a dead host's,
/// finds it so. A cell of another's, whose ID the child was given, is left as it is (TASK-79.82);
/// so is a cell deleted already, whoever's. Returns whether the fork's cell is gone, deleted now
/// or before: `false` for another's.
#[cfg(feature = "full")]
pub async fn delete_fork(
    bucket: &impl Bucket,
    child: CellId,
    owner: u64,
    (holder, token): (u64, u64),
) -> Result<bool, Error> {
    let ours = |found: &Head| found.is_child_of(owner);
    let none = ended(Head::of(Made::Own, owner), holder);
    delete_if(bucket, child, (holder, token), none, ours).await
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::cell::Kind;
    use crate::head::Taking;
    use crate::object_bucket::ObjectBucket;

    /// Board 19989: a failed making ends the head it left, or one landing after it, and no other's:
    /// another host's taking of the cell, which says no more of itself than its holder, among them.
    #[tokio::test]
    async fn only_a_makings_own_head_is_ended_untold() {
        const OURS: u64 = 5;
        let store = Arc::new(object_store::memory::InMemory::new());
        let bucket = &ObjectBucket::new(store, "");
        let ending = async |cell| {
            let takings = &[Taken { epoch: 1, holder: OURS }];
            let maker = Maker { on: OnHost { incarnation: 101, copy: 1 }, token: 20, takings };
            delete_untold(bucket, cell, 7, maker).await.unwrap()
        };
        let taken = async |cell, holder, token| {
            let taking = Taking { holder, token, kind: Some(Kind::Disk), ..Taking::default() };
            let found = head::read(bucket, cell).await.unwrap();
            head::take(bucket, cell, found, &taking).await.unwrap();
        };
        let created = async |n| {
            let cell = layout::test_cell(n);
            assert!(create(bucket, cell, 1).await.unwrap());
            cell
        };

        let late = layout::test_cell(1);
        assert!(ending(late).await);
        assert!(!create(bucket, late, 1).await.unwrap(), "created after its making was given up");
        assert!(ending(late).await, "ended already");

        assert!(ending(created(2).await).await, "never taken");
        let own = created(3).await;
        taken(own, OURS, 20).await;
        assert!(ending(own).await, "taken by its making");

        // Its first taker another host, at the making's own placement.
        let taken_first = created(4).await;
        taken(taken_first, 1, 20).await;
        assert!(!ending(taken_first).await);
        let taken_again = created(5).await;
        taken(taken_again, OURS, 19).await;
        taken(taken_again, 2, 20).await;
        assert!(!ending(taken_again).await);
        // And taken back from it by the making, over what it committed.
        let taken_back = created(9).await;
        taken(taken_back, 1, 20).await;
        taken(taken_back, OURS, 20).await;
        assert!(!ending(taken_back).await);
        // Placed, to be taken by another.
        let placed_later = created(6).await;
        place_token(bucket, placed_later, None, None, 21).await.unwrap();
        assert!(!ending(placed_later).await);

        for (n, on, own) in [
            (7, OnHost { incarnation: 101, copy: 1 }, true),
            (8, OnHost { incarnation: 102, copy: 1 }, false),
            (10, OnHost { incarnation: 101, copy: 2 }, false),
        ] {
            let cell = layout::test_cell(n);
            create_ephemeral(bucket, cell, 1, Kind::Disk, on, None).await.unwrap();
            assert_eq!(ending(cell).await, own);
        }
        for cell in [
            taken_first,
            taken_again,
            taken_back,
            placed_later,
            layout::test_cell(8),
            layout::test_cell(10),
        ] {
            assert!(!head::get(bucket, cell).await.unwrap().unwrap().deleted());
        }
    }
}
