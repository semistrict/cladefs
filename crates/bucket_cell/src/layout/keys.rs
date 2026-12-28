// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Bucket object keys, their owners and the kinds of objects they name.

use super::*;

/// cladefs: the prefix of every tenant's cells' objects: all the bucket's cells (TASK-364).
pub const TENANTS: &str = "tenants/";
/// cladefs: under a cell's prefix, the collector's own: its lease, and what else its passes over
/// the cell keep there; never a pass's candidate (TASK-395.2).
pub(super) const GC: &str = "gc/";
pub(super) const GC_LEASE: &str = "gc/lease";
/// cladefs: under a cell's prefix, the references of forks of its cells ([`reference`]).
pub(super) const REFS: &str = "refs/";
/// cladefs: under a cell's prefix, the marks of the references retired or taken back ([`retired`]).
pub(super) const RETIRED: &str = "retired/";
/// cladefs: under a cell's prefix in another bucket, the markers of its versions mirrored there
/// ([`mirror`], TASK-633.8).
pub(super) const MIRRORS: &str = "mirrors/";
/// cladefs: `/`-terminated prefix of per-run mirror pins under `refs/<at>/` ([`pins`]).
pub(super) const MIRROR_PINS: &str = "mirror-pins/";
/// cladefs: `/`-terminated prefix of per-reader expiring GC pins under `refs/<at>/`
/// ([`reader_pins`], board 16957).
pub(super) const READER_PINS: &str = "reader-pins/";
/// cladefs: `/`-terminated prefix of per-run mirror holds under `refs/<at>/` ([`holds`]).
pub(super) const MIRROR_HOLDS: &str = "mirror-holds/";
/// cladefs: at the bucket's root, the prefix of the hosts' incarnations' tombstones
/// ([`decommissioned`]).
pub(super) const EPHEMERAL: &str = "ephemeral";
/// cladefs: the last word of an incarnation's tombstone ([`decommissioned`], board 8519).
pub(super) const DECOMMISSIONED: &str = "decommissioned";
/// cladefs: at the bucket's root, the prefix of per-process challenger-writes host leases
/// (`hosts/<process_id>/{ping,pong}`, storage 15, bucket layout 47).
pub(super) const HOSTS: &str = "hosts/";
/// cladefs: the challenge object under [`HOSTS`], polled by the host via `If-None-Match`.
pub(super) const LEASE_PING: &str = "ping";
/// cladefs: the response object under [`HOSTS`], written by the host only when challenged.
pub(super) const LEASE_PONG: &str = "pong";
/// cladefs: under a cell's prefix, the read evidence of its versions ([`evidence`], TASK-702.2).
pub(super) const READS: &str = "reads/";
/// cladefs: under an epoch's path, its states ([`state`], doc-33).
pub const STATES: &str = "state/";
/// cladefs: under an epoch's path, its segments ([`segment`], doc-33).
pub const SEGMENTS: &str = "seg/";
/// cladefs: under an epoch's path, its checkpoints ([`checkpoint`], doc-33).
pub const CHECKPOINTS: &str = "ckpt/";
/// cladefs: the prefix of the blocks of object IDs taken ([`objectid_block`]).
pub(super) const OBJECTIDS: &str = "objectid/";
/// cladefs: the bucket's identity object: its format and its number, written once by its formatting
/// ([`crate::identity`], TASK-633.9). No cell's, and no candidate of any pass.
pub const IDENTITY: &str = "identity";
/// cladefs: the record of every bucket, the root bucket's own or a copy of it ([`crate::identity`],
/// TASK-633.9). No cell's, and no candidate of any pass.
pub const BUCKETS: &str = "buckets";
/// cladefs: the global control-plane event log and durable state in the root bucket
/// ([`crate::events`]): a single protobuf object polled via `If-None-Match` by extent daemons and
/// read by the collector. No cell's, and no candidate of any pass.
pub const EVENTS: &str = "events";
/// cladefs: the bucket's metadata ([`crate::metadata`], board 17383): the storage versions it may
/// hold objects of, which a writer adds its own to. No cell's, and no candidate of any pass.
pub const METADATA: &str = "metadata.json";
/// cladefs: what the key of every WAL loss declaration starts with (`wal_loss`), each permanent. No
/// cell's, and no candidate of any pass.
pub const LOST_WAL_VOLUMES: &str = "lost-wal-volumes/";

/// The epoch a key names: its writer's (rule `epoch_keys`); without the rule, none, every writer's
/// objects of one number at one key, as a test shows it needed.
pub(super) fn keyed(epoch: u64) -> u64 {
    if crate::rules().epoch_keys { epoch } else { 0 }
}

pub use extent_frame::segment::{epoch_path, epochs_path, extent_key};

/// The path of `cell`'s segments by the writer of epoch `epoch`: `<C>e/<E>/seg/`.
pub fn segments(cell: CellId, epoch: u64) -> String {
    format!("{}{SEGMENTS}", epoch_path(cell, keyed(epoch)))
}

/// Segment `segment` of `cell` by the writer of epoch `epoch`, `<C>e/<E>/seg/<segment>`: `segment`
/// counts from 0 without gaps, and a writer writes each of its numbers once, so that no key is
/// written twice; the segment is the cell's once its head names it ([`Head`], TASK-407). The epoch
/// first, as an extent's key has it: a writer's keys share all but their numbers, which a
/// checkpoint's table, keeping keys front-coded, stores once.
pub fn segment(cell: CellId, segment: u64, epoch: u64) -> String {
    format!("{}{}", segments(cell, epoch), Padded(segment))
}

/// The path of `cell`'s checkpoints by the writer of epoch `epoch`: `<C>e/<E>/ckpt/`.
pub fn checkpoints(cell: CellId, epoch: u64) -> String {
    format!("{}{CHECKPOINTS}", epoch_path(cell, keyed(epoch)))
}

/// The checkpoint of `cell` as of its segment `segment` by the writer of epoch `epoch`,
/// `<C>e/<E>/ckpt/<segment>`: the cell's newest once its head names it ([`Head::checkpoint`],
/// TASK-407).
pub fn checkpoint(cell: CellId, segment: u64, epoch: u64) -> String {
    format!("{}{}", checkpoints(cell, epoch), Padded(segment))
}

/// The taking record of `cell` ([`Record`]): what made the cell, its keys, its writer's taking
/// (epoch, holder, token), and its WAL's backup peer — one object updated conditionally on a take,
/// a deletion, or the peer's change (doc-33).
pub fn head(cell: CellId) -> String {
    format!("{}head", cell.prefix())
}

/// cladefs: the path of the states of `cell`'s writer of epoch `epoch` ([`state`]):
/// `<C>e/<E>/state/`.
pub fn states_of(cell: CellId, epoch: u64) -> String {
    format!("{}{STATES}", epoch_path(cell, epoch))
}

/// cladefs: state `n` of `cell`'s writer of epoch `epoch` ([`EpochState`], doc-33):
/// `<C>e/<E>/state/<n>`, written once, by that writer alone, each built on the one before (`n`
/// from 0 up), never conditional on another object; it counts once a GET of the record after it
/// finds the record that writer's taking still ([`crate::states`]).
pub fn state(cell: CellId, epoch: u64, n: u64) -> String {
    format!("{}{}", states_of(cell, epoch), Padded(n))
}

/// cladefs: the block of object IDs `block` taken, by one allocator of one process's
/// ([`crate::objectid`], TASK-364): there once taken, and kept for good, so that no other takes
/// it, and none of its IDs is given twice.
pub fn objectid_block(block: u64) -> String {
    format!("{OBJECTIDS}{}", Padded(block))
}

/// cladefs: the prefix of `tenant`'s cells: listed by delimiter, its cells' prefixes
/// ([`crate::cell::of_tenant`]).
pub fn cells_of(tenant: u64) -> String {
    format!("{TENANTS}{}/cells/", Padded(tenant))
}

/// cladefs: the tenant a prefix of a delimiter listing of [`TENANTS`] names, `tenants/<tenant>/`.
pub fn tenant_of_prefix(prefix: &str) -> Option<u64> {
    number(prefix.strip_prefix(TENANTS)?.strip_suffix('/')?)
}

/// cladefs: `tenant`'s KEK object, under the bucket KMS (doc-16, The bucket KMS; TASK-411.27): its
/// KEK wrapped by a master key, created (create-only) on the tenant's first wrap, rewrapped by a
/// rotation of the master keys (conditional), and replaced by a tombstone when the tenant is
/// shredded (`bucket_cell::bucket_kms`). Under the tenant's prefix, beside its cells', no cell's:
/// no collector pass lists it, and none deletes it.
pub fn kek(tenant: u64) -> String {
    format!("{TENANTS}{}/{KEK}", Padded(tenant))
}

/// cladefs: what [`kek`] names under a tenant's prefix.
pub(super) const KEK: &str = "kek";

/// cladefs: the cell whose prefix `key` is under, and the rest of it: none for a key of no cell's.
pub(super) fn in_cell(key: &str) -> Option<(CellId, &str)> {
    let (tenant, rest) = key.strip_prefix(TENANTS)?.split_once('/')?;
    let (id, rest) = rest.strip_prefix("cells/")?.split_once('/')?;
    Some((CellId { tenant: number(tenant)?, id: number(id)? }, rest))
}

/// cladefs: the cell whose prefix `key` is under, a key or a prefix: none for one of no cell's.
pub fn cell_of(key: &str) -> Option<CellId> {
    in_cell(key).map(|(cell, _)| cell)
}

/// cladefs: the number of the bucket a request of `key`, a key or a prefix, goes to (TASK-633.4):
/// that of the bucket its cell's ID carries ([`crate::objectid::bucket_of`]), or, for a key of the
/// tombstones of hosts' incarnations, the bucket it names (board 8517, [`decommissioned`]);
/// none for a key of no cell, or of a cell tests name (number [`crate::identity::NAMED`]), whose
/// requests stay in the bucket asked. What a routed bucket routes by, and the simulation's buckets
/// of regions.
pub fn routed_to(key: &str) -> Option<u16> {
    let number = match ephemeral_under(key) {
        Some((bucket, _)) => bucket,
        None => crate::objectid::bucket_of(cell_of(key)?.id),
    };
    (number != crate::identity::NAMED).then_some(number)
}

/// cladefs: the cell whose whole prefix `prefix` is, as a listing of every object of the cell's
/// names it: none for any other prefix.
pub fn cell_of_prefix(prefix: &str) -> Option<CellId> {
    in_cell(prefix).filter(|(_, rest)| rest.is_empty()).map(|(cell, _)| cell)
}

/// cladefs: the longest key, in bytes, the buckets cells live in take (S3, GCS, Azure; a macOS file
/// bucket's PATH_MAX): a request of a longer one each refuses, for good (board 5861).
pub const MAX_KEY: usize = 1024;

/// cladefs: the collector's lease over `cell`, which its passes over the cell take (doc-7, Garbage
/// collection; TASK-395.2), a [`crate::passed::CollectorLease`]: passes over other
/// cells run beside them, unfenced.
pub fn collector_lease(cell: CellId) -> String {
    format!("{}{GC_LEASE}", cell.prefix())
}

/// cladefs: the prefix of the references of forks of `cell` ([`reference`]): listed by delimiter,
/// its distinct origins, which a pass over it keeps the states of ([`origin`]).
pub fn references(cell: CellId) -> String {
    format!("{}{REFS}", cell.prefix())
}

/// cladefs: the prefix of the references of the forks of `parent` at the end of its segment `at`:
/// listed, their children.
pub fn origin(parent: CellId, at: u64) -> String {
    format!("{}{}/", references(parent), Padded(at))
}

/// cladefs: the reference of the fork of `parent` at the end of its segment `at` to `child`, under
/// the parent's cell, the cell holding what the child inherits, whatever the child's (doc-7,
/// References; TASK-395.2): while it stands, the parent's cell's passes keep the parent's whole
/// state at the origin. Its bytes are a [`Reference`], unique to the fork, so that every writer
/// of it writes the same; the child's cell's passes retire it, computing it from the child's
/// record's origin, never listing it.
pub fn reference(parent: CellId, at: u64, child: CellId) -> String {
    format!("{}{}", origin(parent, at), child_name(child))
}

/// cladefs: the number of the bucket whose tombstones ([`decommissioned`]) tell of the host an
/// ephemeral cell `cell`, or a child forked from it, is on: the one the cell's ID carries.
pub fn ephemeral_bucket(cell: CellId) -> u16 {
    crate::objectid::bucket_of(cell.id)
}

/// cladefs: the prefix of the tombstones of hosts' incarnations in the bucket numbered `bucket`
/// ([`decommissioned`]).
pub fn ephemeral_hosts(bucket: u16) -> String {
    format!("{EPHEMERAL}/{}/", Padded(u64::from(bucket)))
}

/// cladefs: the tombstone of incarnation `incarnation` in the bucket numbered `bucket` (board
/// 8519): there once its decommissioning began, for good.
pub fn decommissioned(bucket: u16, incarnation: u64) -> String {
    format!("{}{}.{DECOMMISSIONED}", ephemeral_hosts(bucket), Padded(incarnation))
}

/// cladefs: the `/`-terminated prefix of every per-process host lease object (`hosts/`).
pub fn host_leases() -> &'static str {
    HOSTS
}

/// cladefs: the challenger-writes lease ping key for host process `host` (`hosts/<host>/ping`).
pub fn host_lease_ping(host: u64) -> String {
    format!("{HOSTS}{}/{LEASE_PING}", Padded(host))
}

/// cladefs: the challenger-writes lease pong key for host process `host` (`hosts/<host>/pong`).
pub fn host_lease_pong(host: u64) -> String {
    format!("{HOSTS}{}/{LEASE_PONG}", Padded(host))
}

/// cladefs: of a key or a prefix under [`ephemeral_hosts`], the bucket it names and the
/// rest after it: none for any other. The bucket's number written as [`ephemeral_hosts`] writes
/// it, fixed-width base 32 ([`Padded`]), alone.
pub(super) fn ephemeral_under(key: &str) -> Option<(u16, &str)> {
    let rest = key.strip_prefix(EPHEMERAL)?.strip_prefix('/')?;
    let (bucket, rest) = rest.split_once('/')?;
    // Not a bucket's number: no tombstone's key.
    let number = u16::try_from(number(bucket)?).ok()?;
    Some((number, rest))
}

/// cladefs: the bucket and incarnation an incarnation's tombstone names, by its key
/// ([`decommissioned`]), if it is one.
pub fn decommissioned_of(key: &str) -> Option<(u16, u64)> {
    let (bucket, rest) = ephemeral_under(key)?;
    let incarnation = rest.strip_suffix(DECOMMISSIONED)?.strip_suffix('.')?;
    Some((bucket, number(incarnation)?))
}

/// cladefs: the `/`-terminated prefix of every per-run mirror pin of `parent`'s version at
/// the end of its segment `at` in another bucket (`refs/<at>/mirror-pins/`, board 11699).
pub fn pins(parent: CellId, at: u64) -> String {
    format!("{}{MIRROR_PINS}", origin(parent, at))
}

/// cladefs: the write-once pin of mirror run `run` for `parent`'s version at the end of its
/// segment `at` in another bucket (doc-23, Mirrors; TASK-633.8; board 11699): a reference of the
/// mirror run's own, among those of the version's children there, which keeps the copy from that
/// bucket's collector while it is made, as a child's reference keeps what it inherits. Disjoint per
/// run so plain unconditional DELETE letting go never removes another run's pin.
pub fn pin(parent: CellId, at: u64, run: u64) -> String {
    format!("{}{}", pins(parent, at), Padded(run))
}

/// cladefs: the `/`-terminated prefix of every expiring per-reader GC pin of `parent` at the
/// end of its segment `at` (`refs/<at>/reader-pins/`, board 16957).
pub fn reader_pins(parent: CellId, at: u64) -> String {
    format!("{}{READER_PINS}", origin(parent, at))
}

/// cladefs: the expiring GC pin of read-only open `run` for `parent` at the end of its segment
/// `at` (board 16957): keeps `parent`'s state at `at` from being collected while refreshed within
/// [`crate::reader_pin::PIN_STALE`], without modifying `parent`'s head. Disjoint per open so
/// unconditional `DELETE` on close never removes another reader's pin.
pub fn reader_pin(parent: CellId, at: u64, run: u64) -> String {
    format!("{}{}", reader_pins(parent, at), Padded(run))
}

/// cladefs: the `/`-terminated prefix of every per-run mirror hold of `parent`'s version at
/// the end of its segment `at` for the bucket numbered `bucket`, in the parent's bucket
/// (`refs/<at>/mirror-holds/<B>/`, board 11699).
pub fn holds(parent: CellId, at: u64, bucket: u16) -> String {
    format!("{}{MIRROR_HOLDS}{}/", origin(parent, at), Padded(u64::from(bucket)))
}

/// cladefs: the write-once hold of mirror run `run` for `parent`'s version at the end of its
/// segment `at` in the bucket numbered `bucket`, in the parent's bucket (doc-23, Mirrors;
/// TASK-633.8; board 11699): a reference of the mirror run's own, among those of the version's
/// children there, which keeps the version's state there whole, and the parent's cell from being
/// removed, with what the version inherits from other cells, while the copy stands. Disjoint per
/// run so plain unconditional DELETE letting go never removes another run's hold; the mirror's
/// bucket's collector lists [`holds`] and deletes all of them as the
/// copy goes.
pub fn hold(parent: CellId, at: u64, bucket: u16, run: u64) -> String {
    format!("{}{}", holds(parent, at, bucket), Padded(run))
}

/// cladefs: the hold key in the parent's bucket corresponding to pin key `key` in `bucket`
/// (board 11699): maps a run's pin (`refs/<at>/mirror-pins/<run>`) to its hold
/// (`refs/<at>/mirror-holds/<B>/<run>`). None if `key` is not a pin.
pub fn hold_of_pin(key: &str, bucket: u16) -> Option<String> {
    let (cell, rest) = in_cell(key)?;
    let rest = rest.strip_prefix(REFS)?;
    let (at, name) = rest.split_once('/')?;
    let at = number(at)?;
    let run = name.strip_prefix(MIRROR_PINS)?;
    Some(hold(cell, at, bucket, number(run)?))
}

/// cladefs: the marker of the mirror of `parent`'s version at the end of its segment `at` in
/// another bucket (doc-23, Mirrors; TASK-633.8): created once every object of the version is
/// copied there, never before; the switch of the version's reads, and of its children's
/// references, to that bucket ([`Mirror`]).
pub fn mirror(parent: CellId, at: u64) -> String {
    format!("{}{MIRRORS}{}", parent.prefix(), Padded(at))
}

/// cladefs: the prefix of the read evidence of `cell`'s versions ([`evidence`]).
pub fn evidence_of_cell(cell: CellId) -> String {
    format!("{}{READS}", cell.prefix())
}

/// cladefs: the prefix of the read evidence of `parent`'s version at the end of its segment `at`
/// that `tenant`'s forks of it wrote ([`evidence`]): what those forks read of it.
pub fn evidence_of(parent: CellId, at: u64, tenant: u64) -> String {
    format!("{}{}/{}/", evidence_of_cell(parent), Padded(at), Padded(tenant))
}

/// cladefs: a recording of what a fork of `parent`'s version at the end of its segment `at`, a
/// cell of `tenant`'s, read of it as it opened ([`crate::evidence`], TASK-702.2): created once, by
/// the fork's host, at an ID it drew, under the version's cell, so that the pass over that cell
/// deletes it with the version, or once newer evidence of the tenant's replaces it.
pub fn evidence(parent: CellId, at: u64, tenant: u64, id: u64) -> String {
    format!("{}{}", evidence_of(parent, at, tenant), Padded(id))
}

/// cladefs: the prefix of the markers of `parent`'s versions mirrored in a bucket ([`mirror`]).
pub fn mirrors(parent: CellId) -> String {
    format!("{}{MIRRORS}", parent.prefix())
}

/// cladefs: `child` as the last part of a reference's key, or its mark's: `TENANT.CELL`.
pub(super) fn child_name(child: CellId) -> String {
    format!("{}.{}", Padded(child.tenant), Padded(child.id))
}

/// cladefs: the mark of the reference of the fork of `parent` at the end of its segment `at` to
/// `child` ([`reference`]), retired or taken back, under the parent's cell beside the references,
/// outside their prefix, which a pass lists by delimiter (TASK-395.13, TASK-395.14): written before
/// the reference is deleted, and kept for good, its bytes a [`Retired`]. The reference is garbage
/// from then on, no record ever to name its fork: one a writer whose read of the child's record
/// came before writes again after, the pass over the parent's cell that lists it beside its mark
/// deletes. Nothing else would look at it again.
pub fn retired(parent: CellId, at: u64, child: CellId) -> String {
    format!("{}{RETIRED}{}/{}", parent.prefix(), Padded(at), child_name(child))
}

/// cladefs: the mark of the reference at `key` ([`retired`]), if it is a reference's key.
pub fn retired_of(key: &str) -> Option<String> {
    match kind(key) {
        Kind::Reference { parent, at, child } => Some(retired(parent, at, child)),
        _ => None,
    }
}

/// cladefs: the origin a prefix of `parent`'s references names, `<C>refs/<at>/`, as a delimiter
/// listing of [`references`] gives it.
pub fn referenced_at(parent: CellId, prefix: &str) -> Option<u64> {
    number(prefix.strip_prefix(&references(parent))?.strip_suffix('/')?)
}

/// cladefs: the origin segment `at` named by an object key under `parent`'s references prefix
/// (`<C>refs/<at>/...`), matching the prefix set returned by `list_delimited(&references(parent))`
/// (board 16736).
pub fn referenced_at_key(refs_prefix: &str, key: &str) -> Option<u64> {
    let (at, _) = key.strip_prefix(refs_prefix)?.split_once('/')?;
    number(at)
}

/// What kind of object a key names, and what its key says. cladefs: an extent's says the segment
/// that names it, `segment`, of the writer of `epoch`, which uploaded it before: what it may yet be
/// named by, as its writer declares it (TASK-79.3, TASK-153.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Segment {
        cell: CellId,
        segment: u64,
        epoch: u64,
    },
    Extent {
        cell: CellId,
        epoch: u64,
        segment: u64,
        sequence: u64,
    },
    Checkpoint {
        cell: CellId,
        segment: u64,
        epoch: u64,
    },
    /// cladefs: a cell's head ([`head`]).
    Head {
        cell: CellId,
    },
    /// cladefs: a block of object IDs taken ([`objectid_block`]).
    ObjectIds {
        block: u64,
    },
    /// cladefs: the bucket's identity ([`IDENTITY`]): kept for good.
    Identity,
    /// cladefs: the record of every bucket ([`BUCKETS`]): kept for good.
    Buckets,
    /// cladefs: a tenant's KEK object under the bucket KMS ([`kek`], TASK-411.27): no cell's, kept
    /// for good.
    Kek {
        tenant: u64,
    },
    /// cladefs: the collector's lease over a cell ([`gc_lease`]).
    CollectorLease {
        cell: CellId,
    },
    /// cladefs: the reference of the fork of `parent`, of the cell it is under, at the end of its
    /// segment `at`, to `child` ([`reference`]): never a candidate.
    Reference {
        parent: CellId,
        at: u64,
        child: CellId,
    },
    /// cladefs: the mark of that reference, retired or taken back ([`retired`]): never a candidate.
    Retired {
        parent: CellId,
        at: u64,
        child: CellId,
    },
    /// cladefs: the pin of the mirror of `parent`'s version at `at` in another bucket ([`pin`]): a
    /// reference of the mirror's own, never a candidate.
    Pin {
        parent: CellId,
        at: u64,
    },
    /// cladefs: an expiring GC pin of a read-only open of `parent` at `at` ([`reader_pin`],
    /// board 16957): keeps `parent`'s state at `at` while refreshed within
    /// [`crate::reader_pin::PIN_STALE`], and is reaped by the collector once stale.
    ReaderPin {
        parent: CellId,
        at: u64,
    },
    /// cladefs: the hold of the mirror of `parent`'s version at `at` in the bucket numbered
    /// `bucket`, in the parent's bucket ([`hold`]): a reference of the mirror's own, never a
    /// candidate.
    Hold {
        parent: CellId,
        at: u64,
        bucket: u16,
    },
    /// cladefs: the marker of the mirror of `cell`'s version at `at` in another bucket
    /// ([`mirror`]).
    Mirror {
        cell: CellId,
        at: u64,
    },
    /// cladefs: the tombstone of a host's incarnation decommissioned ([`decommissioned`], board
    /// 8519): no cell's, never a candidate, kept for good.
    Decommissioned {
        incarnation: u64,
    },
    /// cladefs: challenger-writes lease ping for host process `host` (`hosts/<host>/ping`,
    /// storage 15, bucket layout 47).
    HostLeasePing {
        host: u64,
    },
    /// cladefs: challenger-writes lease pong for host process `host` (`hosts/<host>/pong`,
    /// storage 15, bucket layout 47).
    HostLeasePong {
        host: u64,
    },
    /// cladefs: a recording of what a fork of `parent`'s version at `at`, of `tenant`'s, read of
    /// it ([`evidence`], TASK-702.2): no pass's candidate, nor in its listing's digest; the pass
    /// over `parent` trims it ([`crate::evidence::doomed`]).
    Evidence {
        parent: CellId,
        at: u64,
        tenant: u64,
    },
    /// cladefs: a per-epoch state of a cell's writer of `epoch`, its `n`th ([`state`], doc-33).
    State {
        cell: CellId,
        epoch: u64,
        n: u64,
    },
    Unknown,
}

/// Closed classification of every [`Kind`] for garbage collection (board 17158).
///
/// Destructive collector paths match this enum exhaustively under
/// `#[deny(clippy::wildcard_enum_match_arm)]` so adding any new object or keeper kind cannot
/// compile without defining its liveness check, fail-safe error behavior, and deletion rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A key under `<C>refs/<at>/` that retains an origin `(parent, at)` against collection.
    Keeper(Keeper),
    /// A cell-owned data or writer-state object evaluated against recovered states and epochs.
    CellData(CellData),
    /// The cell's head/taking record (retained until whole-cell removal).
    Head { cell: CellId },
    /// Per-tenant read evidence trimmed by `evidence::doomed`.
    Evidence { parent: CellId, at: u64, tenant: u64 },
    /// A retired-reference mark (`<C>retired/<at>/<child>`).
    Retired { parent: CellId, at: u64, child: CellId },
    /// A cross-bucket mirror marker (`<C>mirrors/<at>`).
    Mirror { cell: CellId, at: u64 },
    /// The collector's own lease (`<C>gc/lease`).
    CollectorLease { cell: CellId },
    /// Global or host-owned metadata never deleted by a cell's cold-bucket GC pass.
    External,
    /// Unrecognized key: fail-safe (never deleted; treated as a live keeper when under `refs/`).
    Unknown,
}

/// Every recognized object kind that retains an origin `(parent, at)` under `<C>refs/<at>/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keeper {
    /// A durable fork's reference (`refs/<at>/<child>`).
    Fork { parent: CellId, at: u64, child: CellId },
    /// An expiring read-only open pin (`refs/<at>/reader-pins/<run>`).
    ReaderPin { parent: CellId, at: u64 },
    /// A cross-bucket mirror hold in the parent's home bucket (`refs/<at>/mirror-holds/<B>/<run>`).
    MirrorHold { parent: CellId, at: u64, bucket: u16 },
    /// A cross-bucket mirror pin in the mirror's bucket (`refs/<at>/mirror-pins/<run>`).
    MirrorPin { parent: CellId, at: u64 },
}

impl Keeper {
    /// The `(parent, at)` origin retained by this keeper.
    #[deny(clippy::wildcard_enum_match_arm)]
    pub const fn origin(self) -> (CellId, u64) {
        match self {
            Self::Fork { parent, at, .. }
            | Self::ReaderPin { parent, at }
            | Self::MirrorHold { parent, at, .. }
            | Self::MirrorPin { parent, at } => (parent, at),
        }
    }
}

/// Cell-owned data and writer-state objects evaluated against recovered live states and epochs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellData {
    Segment { cell: CellId, segment: u64, epoch: u64 },
    Extent { cell: CellId, epoch: u64, segment: u64, sequence: u64 },
    Checkpoint { cell: CellId, segment: u64, epoch: u64 },
    State { cell: CellId, epoch: u64, n: u64 },
}

impl Kind {
    /// Closed collector role for this object kind (board 17158).
    #[deny(clippy::wildcard_enum_match_arm)]
    pub const fn role(self) -> Role {
        match self {
            Self::Segment { cell, segment, epoch } => {
                Role::CellData(CellData::Segment { cell, segment, epoch })
            }
            Self::Extent { cell, epoch, segment, sequence } => {
                Role::CellData(CellData::Extent { cell, epoch, segment, sequence })
            }
            Self::Checkpoint { cell, segment, epoch } => {
                Role::CellData(CellData::Checkpoint { cell, segment, epoch })
            }
            Self::State { cell, epoch, n } => Role::CellData(CellData::State { cell, epoch, n }),
            Self::Head { cell } => Role::Head { cell },
            Self::Evidence { parent, at, tenant } => Role::Evidence { parent, at, tenant },
            Self::Retired { parent, at, child } => Role::Retired { parent, at, child },
            Self::Mirror { cell, at } => Role::Mirror { cell, at },
            Self::CollectorLease { cell } => Role::CollectorLease { cell },
            Self::Reference { parent, at, child } => {
                Role::Keeper(Keeper::Fork { parent, at, child })
            }
            Self::ReaderPin { parent, at } => Role::Keeper(Keeper::ReaderPin { parent, at }),
            Self::Hold { parent, at, bucket } => {
                Role::Keeper(Keeper::MirrorHold { parent, at, bucket })
            }
            Self::Pin { parent, at } => Role::Keeper(Keeper::MirrorPin { parent, at }),
            Self::ObjectIds { .. }
            | Self::Identity
            | Self::Buckets
            | Self::Kek { .. }
            | Self::Decommissioned { .. }
            | Self::HostLeasePing { .. }
            | Self::HostLeasePong { .. } => Role::External,
            Self::Unknown => Role::Unknown,
        }
    }

    /// cladefs: its name, as an operator reads it (`cladefs-gc --dry-run`).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Segment { .. } => "segment",
            Self::Extent { .. } => "extent",
            Self::Checkpoint { .. } => "checkpoint",
            Self::Head { .. } => "head",
            Self::ObjectIds { .. } => "objectid",
            Self::Identity => "identity",
            Self::Buckets => "buckets",
            Self::Kek { .. } => "kek",
            Self::CollectorLease { .. } => "gc-lease",
            Self::Reference { .. } => "reference",
            Self::Retired { .. } => "retired",
            Self::Pin { .. } => "pin",
            Self::ReaderPin { .. } => "reader-pin",
            Self::Hold { .. } => "hold",
            Self::Mirror { .. } => "mirror",
            Self::Decommissioned { .. } => "decommissioned",
            Self::HostLeasePing { .. } => "host-lease-ping",
            Self::HostLeasePong { .. } => "host-lease-pong",
            Self::Evidence { .. } => "evidence",
            Self::State { .. } => "state",
            Self::Unknown => "unknown",
        }
    }
}

/// cladefs: the cell whose object `key` is, if a cell's: every kind under its prefix, the moves of
/// its objects and of their moves, its collector's lease, and the references of forks of
/// its cells, under the parent's cell (`cladefs-gc --usage`, TASK-394, TASK-395.2).
pub fn owner(key: &str) -> Option<CellId> {
    match kind(key) {
        Kind::Segment { cell, .. }
        | Kind::Extent { cell, .. }
        | Kind::Checkpoint { cell, .. }
        | Kind::Head { cell, .. }
        | Kind::State { cell, .. }
        | Kind::Reference { parent: cell, .. }
        | Kind::Retired { parent: cell, .. }
        | Kind::Pin { parent: cell, .. }
        | Kind::ReaderPin { parent: cell, .. }
        | Kind::Hold { parent: cell, .. }
        | Kind::Evidence { parent: cell, .. }
        | Kind::Mirror { cell, .. } => Some(cell),
        Kind::CollectorLease { cell } => Some(cell),
        Kind::ObjectIds { .. }
        | Kind::Decommissioned { .. }
        | Kind::HostLeasePing { .. }
        | Kind::HostLeasePong { .. }
        | Kind::Identity
        | Kind::Buckets
        | Kind::Kek { .. }
        | Kind::Unknown => None,
    }
}

/// The number a key's part writes ([`Padded`]).
pub(super) fn number(text: &str) -> Option<u64> {
    base32_id::parse_padded(text)
}

pub fn kind(key: &str) -> Kind {
    let parsed = || -> Option<Kind> {
        if key == IDENTITY {
            return Some(Kind::Identity);
        }
        if key == BUCKETS {
            return Some(Kind::Buckets);
        }
        if let Some(block) = key.strip_prefix(OBJECTIDS) {
            return Some(Kind::ObjectIds { block: number(block)? });
        }
        if let Some((_, incarnation)) = decommissioned_of(key) {
            return Some(Kind::Decommissioned { incarnation });
        }
        if let Some(rest) = key.strip_prefix(HOSTS) {
            let (host, leaf) = rest.split_once('/')?;
            let host = number(host)?;
            return match leaf {
                LEASE_PING => Some(Kind::HostLeasePing { host }),
                LEASE_PONG => Some(Kind::HostLeasePong { host }),
                _ => None,
            };
        }
        if let Some(tenant) =
            (key.strip_prefix(TENANTS)).and_then(|rest| rest.strip_suffix(KEK)?.strip_suffix('/'))
        {
            return Some(Kind::Kek { tenant: number(tenant)? });
        }
        let (cell, rest) = in_cell(key)?;
        if let Some(rest) = rest.strip_prefix(GC) {
            if rest == GC_LEASE.strip_prefix(GC)? {
                return Some(Kind::CollectorLease { cell });
            }
            // cladefs: no other: the marks of mark-only passes went (board 10545).
            return None;
        }
        // A reference's key, or its mark's, the rest after their prefixes alike.
        let fork = |rest: &str| -> Option<(CellId, u64, CellId)> {
            let (at, child) = rest.split_once('/')?;
            let (tenant, child) = child.split_once('.')?;
            let child = CellId { tenant: number(tenant)?, id: number(child)? };
            Some((cell, number(at)?, child))
        };
        if let Some(rest) = rest.strip_prefix(REFS) {
            if let Some((at, name)) = rest.split_once('/') {
                if let Some(run) = name.strip_prefix(MIRROR_PINS) {
                    number(run)?;
                    return Some(Kind::Pin { parent: cell, at: number(at)? });
                }
                if let Some(run) = name.strip_prefix(READER_PINS) {
                    number(run)?;
                    return Some(Kind::ReaderPin { parent: cell, at: number(at)? });
                }
                if let Some(rest) = name.strip_prefix(MIRROR_HOLDS) {
                    let (bucket, run) = rest.split_once('/')?;
                    number(run)?;
                    // Not a bucket's number: no hold's key.
                    let bucket = u16::try_from(number(bucket)?).ok()?;
                    return Some(Kind::Hold { parent: cell, at: number(at)?, bucket });
                }
            }
            let (parent, at, child) = fork(rest)?;
            return Some(Kind::Reference { parent, at, child });
        }
        if let Some(at) = rest.strip_prefix(MIRRORS) {
            return Some(Kind::Mirror { cell, at: number(at)? });
        }
        if let Some(rest) = rest.strip_prefix(READS) {
            let [at, tenant, id] = rest.split('/').collect::<Vec<_>>()[..] else { return None };
            number(id)?;
            return Some(Kind::Evidence { parent: cell, at: number(at)?, tenant: number(tenant)? });
        }
        if let Some(rest) = rest.strip_prefix(RETIRED) {
            let (parent, at, child) = fork(rest)?;
            return Some(Kind::Retired { parent, at, child });
        }
        if rest == "head" {
            return Some(Kind::Head { cell });
        }
        // cladefs: an object of an epoch, under its path (doc-33, Keys).
        if let Some(rest) = rest.strip_prefix(extent_frame::segment::EPOCHS) {
            let (epoch, rest) = rest.split_once('/')?;
            let epoch = number(epoch)?;
            if let Some(n) = rest.strip_prefix(STATES) {
                return Some(Kind::State { cell, epoch, n: number(n)? });
            }
            if let Some(segment) = rest.strip_prefix(SEGMENTS) {
                return Some(Kind::Segment { cell, segment: number(segment)?, epoch });
            }
            if let Some(segment) = rest.strip_prefix(CHECKPOINTS) {
                return Some(Kind::Checkpoint { cell, segment: number(segment)?, epoch });
            }
            if let Some(rest) = rest.strip_prefix(extent_frame::segment::EXTENTS) {
                let (segment, sequence) = rest.split_once('/')?;
                let (segment, sequence) = (number(segment)?, number(sequence)?);
                return Some(Kind::Extent { cell, epoch, segment, sequence });
            }
        }
        None
    };
    parsed().unwrap_or(Kind::Unknown)
}
