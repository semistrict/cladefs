// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Where cells keep what, in a bucket, and what the objects hold (doc-7, Layout).
//!
//! Numbers in keys are fixed-width base 32 ([`Padded`]), so keys list in numeric order. Objects are
//! read from a bucket, by ranged reads, as [`crate::object`] reads them.

use base32_id::Padded;
use bincode::Options as _;
use extent_device::ExtentId;
use formats::TypeFingerprint;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub use extent_frame::segment::{
    CellId, Chain, Contents, Continued, Footer, Location, NewVersion, epoch_of, tag, writer_of,
};

/// cladefs: a fork's child: its cell, and its owner, which every record of the child names,
/// whoever writes it (TASK-79.82, TASK-153.9).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    TypeFingerprint,
)]
pub struct Child {
    pub cell: CellId,
    pub owner: u64,
}

/// cladefs: the format of a cell's objects, which its record says first
/// ([`Record::format`](crate::record::Record::format)): a reader refuses a cell of any other, newer
/// or older, naming it, and reads none of it, whatever else its bucket holds (doc-11, rule 1;
/// TASK-141.2; doc-28).
///
/// The head object is the cell's taking record ([`Record`]), written on take, deletion, shred, key
/// rotation, and its WAL's backup peer's change; a writer's progress is recorded
/// in immutable per-epoch states ([`EpochState`], [`state`]), each counted once a GET of the record
/// after it still finds the writer's taking ([`crate::states`]). [`Record::ephemeral_owner`] and
/// [`Record::copy`] fence ephemeral cells and hand-overs by a CAS of the record.
///
/// 46: a record names the cell's local directory ([`Record::copy`]), and no pending hand-over: one
/// is a single write ([`crate::head::handover`]). None before it is read (the user, 2026-12-24,
/// hotbed question 744).
///
/// 47: unifies per-process host identity onto one odd non-zero `u64` boot ID (`WalId::Boot` in
/// [`WalPeer`]), records the open host boot ID on persistent cells ([`Record::open_host`]), cleared
/// on clean close once durable commits are uploaded, and adds `hosts/<id>/{ping,pong}`
/// challenger-writes leases to confirm liveness of unclosed hosts without steady-state PUTs.
pub const FORMAT: formats::Format = formats::Format::new("bucket layout", 46, 47);

/// The version of [`FORMAT`] written to a bucket at `storage` (doc-28), if this build writes that.
pub fn format_for_storage(storage: u32) -> Result<u32, formats::GateError> {
    use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE, check_writable_storage};
    const _: () = assert!(
        OLDEST_WRITABLE_STORAGE == 14
            && CURRENT_STORAGE == 15
            && FORMAT.oldest == 46
            && FORMAT.current == 47,
        "the storage versions written changed, or this format did: say which version of it each \
         writes, and drop the encoder of the one no longer written"
    );
    check_writable_storage(storage)?;
    Ok(match storage {
        14 => 46,
        15 => 47,
        _ => unreachable!("checked writable storage range"),
    })
}

/// What the objects of a segment, and its extents stored on their own, are framed as: one of
/// [`FORMAT`]'s versions, that of their bucket ([`format_for_storage`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framing {
    pub format: u32,
}

impl Framing {
    /// That of a bucket at `storage`, if this build writes that.
    pub fn for_storage(storage: u32) -> Result<Self, formats::GateError> {
        Ok(Self { format: format_for_storage(storage)? })
    }

    /// That of a bucket at this build's current storage version.
    #[cfg(any(test, feature = "testing"))]
    pub const fn current() -> Self {
        Self { format: FORMAT.current }
    }
}

/// Returns whether `uuid` carries RFC 9562 UUIDv7 version (`0x7`) and variant (`0b10`) bits.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub const fn is_valid_wal_uuid(uuid: [u8; 16]) -> bool {
    let [_, _, _, _, _, _, b6, _, b8, _, _, _, _, _, _, _] = uuid;
    (b6 >> 4) == 0x7 && (b8 >> 6) == 0b10
}

/// Fixed 6-byte prefix marking a `u64` boot ID encoded as a deterministic RFC 9562 UUIDv7 for
/// storage-14 (`v46::WalPeer`, `wal loss` v2, and legacy `peer.proto`) rolling-upgrade interop.
const BOOT_UUID_MAGIC: [u8; 6] = *b"clboot";

/// Encodes a `u64` boot ID into a deterministic valid RFC 9562 UUIDv7 for storage-14
/// (`v46::WalPeer`, `wal loss` v2, and legacy `peer.proto`) rolling-upgrade interop.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub const fn wal_uuid_of_boot_id(boot_id: u64) -> [u8; 16] {
    let [b0, b1, b2, b3, b4, b5, b6, b7] = boot_id.to_be_bytes();
    let [m0, m1, m2, m3, m4, m5] = BOOT_UUID_MAGIC;
    [m0, m1, m2, m3, m4, m5, 0x70, b0 >> 6, 0x80 | (b0 & 0x3f), b1, b2, b3, b4, b5, b6, b7]
}

/// Extracts the non-zero `u64` boot ID from a wire UUIDv7 produced by [`wal_uuid_of_boot_id`], or
/// `None` for a legacy random UUIDv7 or zero boot ID.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub const fn boot_id_from_wal_uuid(uuid: [u8; 16]) -> Option<u64> {
    let [m0, m1, m2, m3, m4, m5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15] = uuid;
    let [e0, e1, e2, e3, e4, e5] = BOOT_UUID_MAGIC;
    if m0 == e0
        && m1 == e1
        && m2 == e2
        && m3 == e3
        && m4 == e4
        && m5 == e5
        && b6 == 0x70
        && (b7 & !0x03) == 0
        && (b8 >> 6) == 0b10
    {
        let top = (b7 << 6) | (b8 & 0x3f);
        let id = u64::from_be_bytes([top, b9, b10, b11, b12, b13, b14, b15]);
        if id != 0 {
            return Some(id);
        }
    }
    None
}

/// Identifies a backup peer's daemon boot in [`WalPeer`] and [`crate::wal_loss`].
///
/// - [`WalId::Boot`]: unified odd non-zero `u64` boot ID (`storage` 15 / `bucket layout` 47 /
///   `wal loss` v3).
/// - [`WalId::LegacyUuid`]: RFC 9562 UUIDv7 written by a `storage` 14 (`bucket layout` 46 /
///   `wal loss` v2) build, preserved for rolling upgrades and pre-upgrade recovery.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    TypeFingerprint,
)]
pub enum WalId {
    Boot(u64),
    LegacyUuid([u8; 16]),
}

impl Default for WalId {
    fn default() -> Self {
        Self::Boot(0)
    }
}

impl std::fmt::Display for WalId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Boot(id) => write!(f, "{}", base32_id::Short(id)),
            Self::LegacyUuid(uuid) => f.write_str(&format_wal_uuid(uuid)),
        }
    }
}

impl WalId {
    /// Returns the unified `u64` boot ID if this is [`WalId::Boot`].
    pub const fn boot_id(self) -> Option<u64> {
        match self {
            Self::Boot(id) => Some(id),
            Self::LegacyUuid(_) => None,
        }
    }

    /// Validates this ID at the untrusted decode boundary.
    pub fn check(self) -> Result<(), String> {
        match self {
            Self::Boot(0) => Err("invalid wal_peer boot_id 0".into()),
            Self::Boot(_) => Ok(()),
            Self::LegacyUuid(uuid) => {
                if !is_valid_wal_uuid(uuid) {
                    return Err(format!(
                        "invalid wal_peer incarnation UUIDv7 {}",
                        format_wal_uuid(uuid)
                    ));
                }
                if boot_id_from_wal_uuid(uuid).is_some() {
                    return Err(format!(
                        "non-canonical legacy UUID encoding boot_id {}",
                        format_wal_uuid(uuid)
                    ));
                }
                Ok(())
            }
        }
    }

    /// Encodes this ID as a valid 16-byte RFC 9562 UUIDv7 for storage-14 (`v46::WalPeer`,
    /// `wal loss` v2, and legacy `peer.proto`) rolling-upgrade interop.
    pub const fn to_wire_uuid(self) -> [u8; 16] {
        match self {
            Self::Boot(id) => wal_uuid_of_boot_id(id),
            Self::LegacyUuid(uuid) => uuid,
        }
    }

    /// Decodes a 16-byte wire UUIDv7 into [`WalId::Boot`] if it carries the [`wal_uuid_of_boot_id`]
    /// encoding, or [`WalId::LegacyUuid`] otherwise.
    pub const fn from_wire_uuid(uuid: [u8; 16]) -> Self {
        match boot_id_from_wal_uuid(uuid) {
            Some(id) => Self::Boot(id),
            None => Self::LegacyUuid(uuid),
        }
    }

    /// Parses either a base32 `u64` boot ID (trimmed or padded, non-zero) or a canonical 36-char
    /// RFC 9562 hyphenated UUIDv7 string.
    pub fn parse(s: &str) -> Option<Self> {
        if let Some(uuid) = parse_wal_uuid(s) {
            return Some(Self::from_wire_uuid(uuid));
        }
        let id = base32_id::parse(s)?;
        (id != 0).then_some(Self::Boot(id))
    }
}

/// Generates a fresh RFC 9562 UUIDv7 (`48-bit unix_ts_ms | 0x7 | 12-bit rand_a | 0b10 | 62-bit rand_b`)
/// for legacy v46/v2 compatibility tests.
#[cfg(feature = "full")]
pub fn new_wal_uuid_v7() -> [u8; 16] {
    #[cfg(madsim)]
    let (mut bytes, ts) = host_fs::sim_uuid_v7_source();
    #[cfg(not(madsim))]
    let (mut bytes, ts) = {
        let mut bytes = [0u8; 16];
        extent_keys::random::fill(&mut bytes);
        // This branch runs outside the simulation. The simulated ID is built above.
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        (bytes, u64::try_from(ms).unwrap_or(u64::MAX))
    };
    let ts_be = ts.to_be_bytes();
    bytes[0..6].copy_from_slice(&ts_be[2..8]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

/// Formats a 16-byte WAL UUID in canonical lowercase RFC 9562 hyphenated form
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn format_wal_uuid(uuid: [u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (idx, &byte) in uuid.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let hi = usize::from(byte >> 4);
        let lo = usize::from(byte & 0x0f);
        if let (Some(&h), Some(&l)) = (HEX.get(hi), HEX.get(lo)) {
            out.push(char::from(h));
            out.push(char::from(l));
        }
    }
    out
}

/// Parses a canonical 36-character RFC 9562 hyphenated UUIDv7 string (case-insensitive).
/// Returns `None` if malformed or if the version/variant bits are not UUIDv7.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn parse_wal_uuid(s: &str) -> Option<[u8; 16]> {
    let raw = s.as_bytes();
    if raw.len() != 36 {
        return None;
    }
    let hex_nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b.wrapping_sub(b'0')),
            b'a'..=b'f' => Some(b.wrapping_sub(b'a').wrapping_add(10)),
            b'A'..=b'F' => Some(b.wrapping_sub(b'A').wrapping_add(10)),
            _ => None,
        }
    };
    let mut out = [0u8; 16];
    let mut pos: usize = 0;
    for (idx, slot) in out.iter_mut().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            if *raw.get(pos)? != b'-' {
                return None;
            }
            pos = pos.checked_add(1)?;
        }
        let hi = hex_nibble(*raw.get(pos)?)?;
        let next = pos.checked_add(1)?;
        let lo = hex_nibble(*raw.get(next)?)?;
        *slot = (hi << 4) | lo;
        pos = next.checked_add(1)?;
    }
    is_valid_wal_uuid(out).then_some(out)
}

mod keys;

pub use keys::*;

/// A segment: its data, then its footer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub data: Vec<u8>,
    pub footer: Footer,
}

/// cladefs: the cell of tests' cells, of tenant 1.
#[cfg(any(test, feature = "testing"))]
pub const TEST_CELL: CellId = CellId { tenant: 1, id: 1 };

/// cladefs: tests' cell `id`, of [`TEST_CELL`]'s tenant.
#[cfg(any(test, feature = "testing"))]
pub const fn test_cell(id: u64) -> CellId {
    CellId { tenant: TEST_CELL.tenant, id }
}

/// cladefs: the default tenant (TASK-364), of the cells made for no tenant: public bases, images,
/// tests'. Its versions fork into any tenant's cells, shared or not ([`Version::shared`]).
pub const DEFAULT_TENANT: u64 = 0;

/// cladefs: whether a fork of a version of `parent` into a cell of `tenant`'s crosses tenants: one
/// that does forks only a version shared ([`Version::shared`], TASK-395.7), the default tenant's
/// versions forking into any tenant's cells.
pub fn crosses(parent: CellId, tenant: u64) -> bool {
    parent.tenant != tenant && parent.tenant != DEFAULT_TENANT
}

/// Where a cell was forked from: ordered by its parent, then its segment, so that the forks made
/// at one segment sort together. Carries the writer `epoch` of segment `at` so cross-cell recovery
/// reads `checkpoint(parent, at, epoch)` directly without reading `parent`'s head (board 6017).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    TypeFingerprint,
)]
pub struct Origin {
    pub parent: CellId,
    pub at: u64,
    pub epoch: u64,
}

/// cladefs: the copy ([`Head::copy`]) of a directory whose name gives none, one its maker chose the
/// path of: any number may go by it, on any hosts.
pub const UNNAMED_COPY: u64 = 1;

/// A cell's head as a reader finds it (doc-33): what made it and whose it is ([`crate::record`]),
/// its keys ([`crate::keys`]), its kind ([`crate::cell`]), its writer's taking (of the epoch after
/// the taking before, by `holder`, with the fencing token `token`), and what the cell holds: its
/// segments to `end`, its newest checkpoint, and its versions.
///
/// The head object in the bucket is the taking record alone ([`Record`]), written on take,
/// deletion, shred, key rotation, or its WAL's backup peer's change. What the cell holds is
/// recorded in its newest per-epoch state ([`EpochState`]): [`crate::head::read`] reads the record,
/// then the newest state, and joins them here. Epoch 0 is a head made and never taken, a fork's
/// child's until its fork is made; [`Head::FINAL`] a deleted cell's: no writer takes it again.
/// Heads are never deleted, except with a dead cell ([`Head::removable`]).
///
/// Never encoded as it is: a writer writes a [`Record`] and its [`EpochState`]s
/// ([`Record::of`], [`EpochState::of`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    /// The format of the cell's objects ([`FORMAT`]), first, so that a reader of any format reads
    /// it before the rest ([`Record::decode`]).
    pub format: u32,
    /// The cell's owner: a number its maker chose at random, unique to that making, which every
    /// head of the cell names, whoever writes it ([`Child::owner`]). So no two makers of one cell
    /// ID write the same bytes, and a create that finds a head there tells its own, landed though
    /// its answer was lost, from another's (TASK-79.82, TASK-153.9).
    pub owner: u64,
    /// What made the cell ([`crate::record::Made`]).
    pub made: crate::record::Made,
    /// cladefs: what the cell holds, which says what opens it, given by its first writer (doc-20).
    pub kind: Option<crate::cell::Kind>,
    /// cladefs: the cell's KEK, every generation of it, each wrapped by its tenant's KEK in the
    /// KMS (doc-16, TASK-411.3): every cell is made with one, none in the clear (TASK-411.28).
    pub keks: Vec<crate::keys::Kek>,
    /// cladefs: whether the cell was shredded, its KEKs taken out ([`crate::keys::shred`],
    /// TASK-411.7): no one takes it again.
    pub shredded: bool,
    /// cladefs: the cell's DEK, each generation of it, wrapped by its KEK, oldest first: given by
    /// its first writer's taking ([`crate::keys::taking`]); a writer's ring of a head with none is
    /// refused (TASK-411.28).
    pub deks: Vec<crate::keys::Dek>,
    /// cladefs: the DEKs of every ancestor of another cell whose objects the cell reads, each
    /// generation, rewrapped under its own KEK (doc-16, Forks and shared versions; TASK-411.4),
    /// given by its fork's host as it makes the fork, so that its readers need no other cell's
    /// KEK, nor another tenant's KMS.
    pub inherited: Vec<crate::keys::InheritedDek>,
    pub epoch: u64,
    /// Who took it: unique to each taking, so that a write of it is recognised.
    pub holder: u64,
    /// The fencing token it was taken with, its writer's placement's, which no lower one takes the
    /// head from (TASK-39.7); `u64::MAX` once deleted.
    pub token: u64,
    /// The number of segments the cell holds: 0 to `end`, without gaps.
    pub end: u64,
    /// cladefs: the swaps of the taking record before this one ([`crate::head`]): one more each
    /// swap, so that every write of the record writes bytes of its own. A backend that conditions a
    /// write on an ETag of the object's bytes (S3's MD5) then never takes a delayed write,
    /// conditional on a version the record held, for one it holds again.
    pub swaps: u64,
    /// The epochs of the writers of those segments, in runs: from each run's first number on, to
    /// the next run's, the segments are of its epoch. A run a takeover, at most.
    pub runs: Vec<(u64, u64)>,
    /// The cell's newest checkpoint, by its number and its writer's epoch, if it has one.
    pub checkpoint: Option<(u64, u64)>,
    /// cladefs: the cell's versions, oldest first (doc-18, TASK-476): each a name for its state
    /// as of a segment it names, kept for as long as it names it. A writer records versions in its
    /// [`EpochState`]s; a deletion's final head names none.
    pub versions: Vec<Version>,
    /// cladefs: the epoch the cell's first claim opened, as its record says; none for a cell never
    /// opened by a claim ([`Head::opened_epoch`]).
    pub opened: Option<u64>,
    /// cladefs: the versions dropped that the state's `end` does not cover the cutting segments of
    /// ([`EpochState::dropped`]), so that a taker counting segments past it does not bring them
    /// back.
    pub dropped: Vec<u64>,
    /// cladefs: the state the progress is read from, by its epoch and number; none if from no
    /// state yet.
    pub state: Option<(u64, u64)>,
    /// cladefs: the level its maker made the cell at, as its record names it
    /// ([`Record::level`], board 16425); none until its first writer names it.
    pub level: Option<Fsync>,
    /// The local directory that is the cell ([`Record::copy`]).
    pub copy: Option<u64>,
    /// The incarnation of the host an ephemeral cell is on, which holds nothing in the bucket
    /// (`end == 0`): its record's [`Record::ephemeral_owner`], or [`Record::promoting`].
    pub ephemeral_owner: Option<u64>,
    /// The backup peer that may hold the cell's commits not uploaded yet ([`Record::wal_peer`]).
    pub wal_peer: Option<WalPeer>,
    /// The per-process boot ID of the extent daemon currently holding this persistent cell open
    /// ([`Record::open_host`]); `None` when cleanly closed, deleted, shredded, or ephemeral.
    pub open_host: Option<u64>,
}

/// Process-scoped backup peer holding un-uploaded `Fsync::Wal` commits (`storage` v12 / `bucket
/// layout` v44, unified onto `WalId::Boot(u64)` in `storage` 15 / `bucket layout` 47;
/// `docs/design/peer-wal.md`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct WalPeer {
    /// Writer epoch that attached this backup peer.
    pub epoch: u64,
    /// Backup daemon's per-boot ID ([`WalId::Boot`]) or legacy storage-14 UUIDv7
    /// ([`WalId::LegacyUuid`]).
    pub incarnation: WalId,
    /// Peer gRPC endpoint (`host:port`) for direct recovery contact.
    pub addr: String,
}

/// Maximum byte length of [`WalPeer::addr`].
pub const MAX_WAL_PEER_ADDR_LEN: usize = 256;

impl WalPeer {
    /// Whether this names the replica that the backup process `incarnation` holds for the writer of
    /// `epoch`. Never by [`Self::addr`]: the writer dialled the host by a name of its choosing,
    /// which needn't be the one the host has for itself.
    pub fn names(&self, epoch: u64, incarnation: WalId) -> bool {
        self.epoch == epoch && self.incarnation == incarnation
    }

    /// Validates `self` against the owning taking record's epoch at the untrusted decode boundary.
    pub fn check(&self, record_epoch: u64) -> Result<(), String> {
        if self.epoch == 0 || self.epoch > record_epoch {
            return Err(format!("wal_peer epoch {} outside 1..={record_epoch}", self.epoch));
        }
        self.incarnation.check()?;
        if self.addr.is_empty()
            || self.addr.len() > MAX_WAL_PEER_ADDR_LEN
            || self.addr.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(format!("invalid wal_peer addr ({} bytes)", self.addr.len()));
        }
        Ok(())
    }
}

/// cladefs: what a guest's fsync waits for in a cell (doc-12, doc-21, board 16717): its
/// commit's level. The sync family (sync, syncfs, unmount) waits for [`Fsync::Wal`] in a Peer
/// WAL cell, and for its upload in an [`Fsync::Ordered`] cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub enum Fsync {
    /// In the daemon's memory, in order: survives what leaves the daemon alive.
    #[default]
    Ordered,
    /// Appended to the host's WAL and its backup peer's, which the cell's record names
    /// ([`WalPeer`], `docs/design/peer-wal.md`).
    Wal,
}

/// cladefs: a cell's taking record (doc-33, board 16319): its head object, which holds what a take,
/// a deletion, a shred, a key rotation, and its WAL's backup peer's change
/// write, with the condition every head write
/// has (S3 If-Match, GCS generation, Azure ETag). A writer's progress is in its [`EpochState`]s;
/// no ordinary commit writes the record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct Record {
    /// [`FORMAT`], first, as every head's.
    pub format: u32,
    pub owner: u64,
    pub made: crate::record::Made,
    pub kind: Option<crate::cell::Kind>,
    pub keks: Vec<crate::keys::Kek>,
    pub shredded: bool,
    pub deks: Vec<crate::keys::Dek>,
    pub inherited: Vec<crate::keys::InheritedDek>,
    pub epoch: u64,
    pub holder: u64,
    pub token: u64,
    /// One more each write, so that every write of the record writes bytes of its own (S3's ETag
    /// is the bytes' MD5, and record writes can repeat bytes: a cell handed A to B to A).
    pub swaps: u64,
    /// The incarnation of the host of an ephemeral cell that a build before promoted, moving it
    /// into the bucket in place, and never finished (the user, 2026-12-26: promotion is gone). No
    /// promotion sets it any more, and it is read as what the cell is ([`Head::joined`]): a
    /// persistent cell once a state of it holds segments, as its promotion wrote that state last,
    /// with all of the cell in the bucket; else an ephemeral one, on that host. A take
    /// promotion made left that one an epoch, which [`Record::ephemeral_owner`] has none of, so it
    /// keeps this spelling for as long as it is ephemeral ([`Record::of`]).
    pub promoting: Option<u64>,
    /// The epoch a cell's first claim opened, set by that claim alone (a cell never opened, with
    /// nothing to carry, opens at its claim): until that epoch's writer writes a state, readers
    /// find it here; once any state is written, the newest state's epoch is the one opened.
    pub opened: Option<u64>,
    /// The level its maker made the cell at (board 16425; the user, 2026-12-06, in conversation):
    /// set by its making, and carried by every write of the record after, as `made` is.
    pub level: Option<Fsync>,
    /// The one local directory that is the cell, of those any host has of it: a random number,
    /// never 0, drawn as the directory was made, and in its name. Every other directory of the cell
    /// is a leftover. An ephemeral cell always names one; a persistent cell, its writer's, if that
    /// has any: a backup peer that uploads for it leaves it as it is. A hand-over changes it for
    /// good, so that who holds a directory tells from the record alone whether the cell left it.
    pub copy: Option<u64>,
    /// Host incarnation owning an ephemeral cell while `end == 0`. Mutually exclusive with
    /// `promoting`, `wal_peer`, and `epoch != 0`.
    pub ephemeral_owner: Option<u64>,
    /// Process-scoped NVMe backup peer holding un-uploaded `Fsync::Wal` commits
    /// (`docs/design/peer-wal.md`). Mutually exclusive with `ephemeral_owner`, `promoting`,
    /// deleted, shredded, and unclaimed (`epoch == 0`) records.
    pub wal_peer: Option<WalPeer>,
    /// Per-process lease ID of the extent daemon currently holding this persistent cell open
    /// (storage 15, bucket layout 47). Set on take, cleared to `None` on clean close after all
    /// durable commits are uploaded, and checked via `hosts/<id>/{ping,pong}` if left behind by a
    /// crash. Or the ID, which nobody answers for, of the `cladefsctl sweep-storage` whose take of
    /// the cell is not over ([`crate::upgrade`]): left behind by one that died, it reads as a
    /// crashed host's. Mutually exclusive with `ephemeral_owner`, `promoting`, deleted, shredded, and
    /// unclaimed (`epoch == 0`) records.
    pub open_host: Option<u64>,
}

/// Frozen taking record for bucket layout 46 (storage 14), preserved for reading v46 buckets and
/// writing under the storage-14 ratchet. Named `Record` and `WalPeer` inside their own module so
/// their `{:#?}` output and `TypeFingerprint` match the frozen golden corpus
/// (`formats/bucket-layout/46/head-*.txt`).
pub(crate) mod v46 {
    use super::*;

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
    pub(crate) struct WalPeer {
        pub epoch: u64,
        pub incarnation: [u8; 16],
        pub addr: String,
    }

    impl From<WalPeer> for super::WalPeer {
        fn from(old: WalPeer) -> Self {
            Self {
                epoch: old.epoch,
                incarnation: WalId::from_wire_uuid(old.incarnation),
                addr: old.addr,
            }
        }
    }

    impl WalPeer {
        pub(crate) fn from_peer(peer: &super::WalPeer) -> Self {
            Self {
                epoch: peer.epoch,
                incarnation: peer.incarnation.to_wire_uuid(),
                addr: peer.addr.clone(),
            }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
    pub(crate) struct Record {
        pub format: u32,
        pub owner: u64,
        pub made: crate::record::Made,
        pub kind: Option<crate::cell::Kind>,
        pub keks: Vec<crate::keys::Kek>,
        pub shredded: bool,
        pub deks: Vec<crate::keys::Dek>,
        pub inherited: Vec<crate::keys::InheritedDek>,
        pub epoch: u64,
        pub holder: u64,
        pub token: u64,
        pub swaps: u64,
        pub promoting: Option<u64>,
        pub opened: Option<u64>,
        pub level: Option<Fsync>,
        pub copy: Option<u64>,
        pub ephemeral_owner: Option<u64>,
        pub wal_peer: Option<WalPeer>,
    }

    impl From<Record> for super::Record {
        fn from(old: Record) -> Self {
            Self {
                format: old.format,
                owner: old.owner,
                made: old.made,
                kind: old.kind,
                keks: old.keks,
                shredded: old.shredded,
                deks: old.deks,
                inherited: old.inherited,
                epoch: old.epoch,
                holder: old.holder,
                token: old.token,
                swaps: old.swaps,
                promoting: old.promoting,
                opened: old.opened,
                level: old.level,
                copy: old.copy,
                ephemeral_owner: old.ephemeral_owner,
                wal_peer: old.wal_peer.map(Into::into),
                open_host: None,
            }
        }
    }

    impl Record {
        pub(crate) fn from_record(record: &super::Record) -> Self {
            Self {
                format: 46,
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
                level: record.level,
                copy: record.copy,
                ephemeral_owner: record.ephemeral_owner,
                wal_peer: record.wal_peer.as_ref().map(WalPeer::from_peer),
            }
        }
    }
}

/// cladefs: what a cell's writer of `epoch` acknowledged, as of its `n`th state
/// (doc-33, board 16319): written at [`state`], once, after everything it names was acknowledged;
/// it counts once a GET of the record after it finds the record that writer's taking still.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct EpochState {
    /// [`FORMAT`], first.
    pub format: u32,
    /// Its writer's epoch, and its number: its key's ([`state`]), which a reader checks it holds.
    pub epoch: u64,
    pub n: u64,
    /// The cell's segments acknowledged: `0..end`, a lower bound of the cell's.
    pub end: u64,
    /// The runs of the epochs closed before `epoch`, each from its first segment on, to the next
    /// run's, the last to `closed_end`; segments `closed_end..end` are `epoch`'s.
    pub runs: Vec<(u64, u64)>,
    /// Where the closed epochs end: its first state's take froze it there.
    pub closed_end: u64,
    /// The newest checkpoint named, by its segment and its writer's epoch.
    pub checkpoint: Option<(u64, u64)>,
    /// The cell's versions, oldest first.
    pub versions: Vec<Version>,
    /// The versions dropped whose cutting segments `end` does not cover yet: a taker counting
    /// segments past `end` does not bring them back from their footers (rule `dropped_named`).
    pub dropped: Vec<u64>,
}

impl Record {
    /// `head`'s record: what its taking holds, its progress none of. Of this format.
    pub fn of(head: &Head) -> Self {
        // An ephemeral cell of an epoch is one a promotion took and never finished.
        let (promoting, ephemeral_owner) = match head.epoch {
            0 => (None, head.ephemeral_owner),
            _ => (head.ephemeral_owner, None),
        };
        Self {
            format: FORMAT.current,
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
            swaps: head.swaps,
            promoting,
            opened: head.opened,
            level: head.level,
            copy: head.copy,
            ephemeral_owner,
            wal_peer: head.wal_peer.clone(),
            open_host: head.open_host,
        }
    }

    pub fn deleted(&self) -> bool {
        self.epoch == Head::FINAL
    }

    /// The record of `cell` that `bytes` encode: refused as corrupt if what
    /// it says can't be (an untrusted bucket's object, as a head is).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(cell: CellId, bytes: &[u8]) -> Result<Self, crate::Error> {
        let format: u32 = decode(bytes.get(..4).unwrap_or(bytes))?;
        FORMAT.check(format).map_err(|_| crate::Error::Format { cell, format })?;
        let record: Self = match format {
            46 => decode::<v46::Record>(bytes)?.into(),
            47 => decode(bytes)?,
            _ => return Err(crate::Error::Format { cell, format }),
        };
        let corrupt = |what: String| Err(crate::Error::Corrupt(format!("{cell}'s record: {what}")));
        if record.epoch == Head::FINAL.saturating_sub(1) {
            return corrupt(format!("live epoch {} exhausted (adjacent to FINAL)", record.epoch));
        }
        if record.swaps == u64::MAX {
            return corrupt("swaps counter exhausted".into());
        }
        if record.promoting.is_some() && record.deleted() {
            return corrupt(format!("promoting {:?} once deleted", record.promoting));
        }
        if let Some(opened) = record.opened
            && (opened == 0
                || opened >= Head::FINAL.saturating_sub(1)
                || (!record.deleted() && opened > record.epoch))
        {
            return corrupt(format!("opened {opened} at epoch {}", record.epoch));
        }
        if record.made.origin().is_some_and(|origin| origin.parent == cell) {
            return corrupt("names the cell itself as its origin".into());
        }
        // Its level (board 16425, board 16717, review 899 #5291): `Fsync::Ordered` of a cell opened
        // from its first epoch; `Fsync::Wal` of any already claimed and opened.
        if let Some(level) = record.level {
            let valid = match level {
                Fsync::Ordered => record.opened == Some(1),
                Fsync::Wal => record.epoch != 0 && record.opened.is_some(),
            };
            if !valid {
                return corrupt(format!(
                    "level {level:?} of a cell epoch {}, opened {:?}",
                    record.epoch, record.opened
                ));
            }
        }
        if let Err(why) = record.check_owned() {
            return corrupt(why);
        }
        Ok(record)
    }

    /// Whether what it says of who holds the cell can be: its ephemeral owner, its copy and its
    /// WAL's backup peer. Checked of what a record's bytes say, and of what is to be written.
    fn check_owned(&self) -> Result<(), String> {
        // A copy: a live cell's alone, of a host's that holds it or a writer's that took it; one
        // that only a host's directory holds names that directory.
        let on_host = self.ephemeral_owner.is_some() || self.promoting.is_some();
        let fits = match self.copy {
            Some(copy) => copy != 0 && !self.deleted() && (on_host || self.epoch != 0),
            None => !on_host,
        };
        if !fits {
            return Err(format!(
                "copy {:?} of a cell of epoch {}, ephemeral_owner {:?}, promoting {:?}",
                self.copy, self.epoch, self.ephemeral_owner, self.promoting
            ));
        }
        // An ephemeral cell's owner: a non-zero incarnation, the cell never taken, nor being
        // promoted, deleted, or shredded, and made by a creation or a fork.
        if let Some(ephemeral_owner) = self.ephemeral_owner
            && (ephemeral_owner == 0
                || self.epoch != 0
                || self.shredded
                || self.promoting.is_some()
                || self.wal_peer.is_some()
                || self.holder != 0
                || self.token != 0
                || self.opened.is_some()
                || self.level.is_some()
                || self.made == crate::record::Made::Own)
        {
            return Err(format!(
                "invalid ephemeral_owner {ephemeral_owner} (epoch {}, promoting {:?}, shredded {}, \
                 wal_peer {}, holder {}, token {}, made {:?})",
                self.epoch,
                self.promoting,
                self.shredded,
                self.wal_peer.is_some(),
                self.holder,
                self.token,
                self.made
            ));
        }
        // A WAL's backup peer: an active cell's alone, a writer's of an epoch of it.
        if let Some(peer) = &self.wal_peer {
            if self.deleted() || self.shredded || self.epoch == 0 || self.promoting.is_some() {
                return Err(format!(
                    "wal_peer on invalid record (epoch {}, shredded {}, promoting {:?})",
                    self.epoch, self.shredded, self.promoting
                ));
            }
            peer.check(self.epoch)?;
        }
        // Open host process lease ID: an active persistent cell's alone.
        if let Some(open_host) = self.open_host
            && (open_host == 0
                || self.deleted()
                || self.shredded
                || self.epoch == 0
                || self.ephemeral_owner.is_some()
                || self.promoting.is_some())
        {
            return Err(format!(
                "invalid open_host {open_host} (epoch {}, shredded {}, ephemeral_owner {:?}, \
                 promoting {:?})",
                self.epoch, self.shredded, self.ephemeral_owner, self.promoting
            ));
        }
        Ok(())
    }

    /// Its object's bytes in a bucket at `storage` (doc-28), and their version of [`FORMAT`]:
    /// refused if this build doesn't write that, or if what the record says can't be, so that none
    /// a reader refuses is written.
    pub fn encode_for_storage(&self, storage: u32) -> Result<(u32, Vec<u8>), crate::Error> {
        let format = format_for_storage(storage)?;
        self.check_owned().map_err(crate::Error::Corrupt)?;
        let bytes = match format {
            46 => encode(&v46::Record::from_record(self)),
            47 => encode(&Self { format, ..self.clone() }),
            _ => unreachable!("format_for_storage returns 46 or 47"),
        };
        Ok((format, bytes))
    }

    /// [`Record::encode_for_storage`] at this build's current storage version.
    #[cfg(any(test, feature = "testing"))]
    pub fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        Ok(self.encode_for_storage(formats::gates::CURRENT_STORAGE)?.1)
    }
}

impl EpochState {
    /// The state of the writer of `epoch`, its `n`th, naming what `head` holds: its runs of other
    /// epochs closed, and its segments of `epoch`'s after them.
    pub fn of(head: &Head, epoch: u64, n: u64) -> Self {
        let mut runs = head.runs.clone();
        let closed_end = match runs.last() {
            Some(&(from, last)) if last == epoch => {
                runs.pop();
                from
            }
            _ => head.end,
        };
        Self {
            format: FORMAT.current,
            epoch,
            n,
            end: head.end,
            runs,
            closed_end,
            checkpoint: head.checkpoint,
            versions: head.versions.clone(),
            dropped: head.dropped.clone(),
        }
    }

    /// The runs it names, those of `epoch`'s among them: every segment of `0..end`.
    pub fn all_runs(&self) -> Vec<(u64, u64)> {
        let mut runs = self.runs.clone();
        if self.end > self.closed_end {
            runs.push((self.closed_end, self.epoch));
        }
        runs
    }

    /// Refuses `bytes`, a state of `cell`'s, unless of [`FORMAT`]'s version: what every version
    /// says first.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn check_format(cell: CellId, bytes: &[u8]) -> Result<(), crate::Error> {
        let format: u32 = decode(bytes.get(..4).unwrap_or(bytes))?;
        FORMAT.check(format).map_err(|_| crate::Error::Format { cell, format })?;
        Ok(())
    }

    /// The state at `cell`'s key of `epoch`'s `n`th that `bytes` encode: refused as corrupt if it
    /// says it is another's, or what it says can't be.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(cell: CellId, epoch: u64, n: u64, bytes: &[u8]) -> Result<Self, crate::Error> {
        Self::check_format(cell, bytes)?;
        let state: Self = decode(bytes)?;
        if (state.epoch, state.n) != (epoch, n) {
            return Err(crate::Error::Corrupt(format!(
                "{}: holds the state of {}.{}",
                self::state(cell, epoch, n),
                state.epoch,
                state.n
            )));
        }
        state.check(cell)?;
        Ok(state)
    }

    /// Its object's bytes in a bucket at `storage` (doc-28), and their version of [`FORMAT`]:
    /// refused if this build doesn't write that.
    pub fn encode_for_storage(&self, storage: u32) -> Result<(u32, Vec<u8>), crate::Error> {
        let format = format_for_storage(storage)?;
        Ok((format, encode(&Self { format, ..self.clone() })))
    }

    /// Its object's bytes, of [`FORMAT`]'s current version.
    #[cfg(any(test, feature = "testing"))]
    pub fn encode(&self) -> Vec<u8> {
        encode(&Self { format: FORMAT.current, ..self.clone() })
    }

    /// Whether what it says can be: its runs name every segment of `0..closed_end`, in order, of
    /// closed epochs; its checkpoint and versions are of segments it names.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn check(&self, cell: CellId) -> Result<(), crate::Error> {
        let corrupt = |what: String| {
            Err(crate::Error::Corrupt(format!("{cell}'s state {}.{}: {what}", self.epoch, self.n)))
        };
        if self.epoch == 0 || self.epoch >= Head::FINAL.saturating_sub(1) || self.n == u64::MAX {
            return corrupt("no epoch's".into());
        }
        if self.end == u64::MAX || self.closed_end > self.end {
            return corrupt(format!("closed end {} past end {}", self.closed_end, self.end));
        }
        let from_zero = self.runs.first().is_none_or(|&(from, _)| from == 0);
        let ascending =
            self.runs.windows(2).all(|pair| matches!(pair, [(a, e), (b, f)] if a < b && e < f));
        let within =
            self.runs.iter().all(|&(from, run)| from < self.closed_end && run < self.epoch);
        let named = self.closed_end == 0 || !self.runs.is_empty();
        if !(from_zero && ascending && within && named) {
            return corrupt(format!(
                "runs {:?} not naming every segment to {}, in order",
                self.runs, self.closed_end
            ));
        }
        if self.checkpoint.is_some_and(|(segment, _)| segment >= self.end) {
            return corrupt(format!("checkpoint {:?} past end {}", self.checkpoint, self.end));
        }
        if self.versions.iter().any(|version| version.at >= self.end) {
            return corrupt(format!("a version past end {}", self.end));
        }
        Ok(())
    }
}

/// cladefs: a version a head names ([`Head::versions`], doc-18, doc-20): its ID, which the footer
/// of the segment making it named ([`NewVersion`]); the segment it is at and that segment's writer
/// `epoch` (board 6017); and whether forks of it may be of other tenants' cells (doc-7, Shared
/// versions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct Version {
    pub id: u64,
    pub at: u64,
    pub epoch: u64,
    pub shared: bool,
}

/// cladefs: the most versions a head names (doc-18): an acknowledgement writes them all, 25 bytes
/// each, so that a head stays a few KB. A cut past it is refused, unless its window drops the
/// oldest.
pub const MAX_VERSIONS: usize = 256;

/// cladefs: what a record and the newest state read after it make ([`Head::joined`], doc-33).
#[derive(Debug)]
pub enum Joined {
    /// The cell's head.
    Head(Head),
    /// The state is of an epoch past the record's: a take landed between the two reads, its claim
    /// and its taker's state. A race, never corruption: each reader says what it does then, as it
    /// read the record (board 16361).
    Behind,
}

impl Head {
    pub const FINAL: u64 = u64::MAX;

    /// A head of `cell` made by `made`, of `owner`, of this format, never taken.
    pub fn of(made: crate::record::Made, owner: u64) -> Self {
        Self { format: FORMAT.current, owner, made, ..Self::default() }
    }

    /// Whether the cell was deleted: no writer takes it again.
    pub fn deleted(&self) -> bool {
        self.epoch == Self::FINAL
    }

    /// cladefs: whether the cell is in the local directory `copy`, and in no other: not one of the
    /// name every directory outside an extent daemon's disks goes by ([`UNNAMED_COPY`]).
    pub fn is_in(&self, copy: Option<u64>) -> bool {
        copy.is_some_and(|copy| copy > UNNAMED_COPY) && self.copy == copy
    }

    /// cladefs: `cell`'s head as a reader finds it of `record` and its newest state, `state`, if it
    /// has one, read after it (doc-33): the record's taking, and the progress of the state, else
    /// none. A deleted cell's versions are gone with it.
    /// Of a record that says `promoting`, the state tells whether the cell is ephemeral: with none
    /// read, it is taken for that ([`Record::promoting`]).
    /// [`Joined::Behind`] if the state is of an epoch past the record's: a claim that landed after
    /// the record was read, and its taker's state, which no record read after them is ever behind
    /// (the spec's `OpenedFor`, whose read is one step, never sees it).
    pub fn joined(
        cell: CellId,
        record: Record,
        state: Option<EpochState>,
    ) -> Result<Joined, crate::Error> {
        if state.as_ref().is_some_and(|state| state.epoch > record.epoch) {
            return Ok(Joined::Behind);
        }
        let from = state.as_ref().map(|state| (state.epoch, state.n));
        let progress = state.unwrap_or_default();
        let (ephemeral_owner, copy) = match record.promoting {
            // All of it is in the bucket: a persistent cell, which no host's directory is.
            Some(_) if progress.end != 0 => (None, None),
            Some(owner) => (Some(owner), record.copy),
            None => (record.ephemeral_owner, record.copy),
        };
        if record.ephemeral_owner.is_some() && progress.end != 0 {
            return Err(crate::Error::Corrupt(format!(
                "{cell}: ephemeral_owner {:?} with non-zero end {}",
                record.ephemeral_owner, progress.end
            )));
        }
        let deleted = record.deleted();
        Ok(Joined::Head(Self {
            format: record.format,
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
            end: progress.end,
            swaps: record.swaps,
            runs: progress.all_runs(),
            checkpoint: progress.checkpoint,
            versions: if deleted { Vec::new() } else { progress.versions },
            opened: record.opened,
            dropped: progress.dropped,
            state: from,
            level: record.level,
            copy,
            ephemeral_owner,
            wal_peer: record.wal_peer,
            open_host: record.open_host,
        }))
    }

    /// cladefs: the epoch whose progress the head holds, the one opened last (doc-33): its newest
    /// state's, else the one its first claim opened.
    pub fn opened_epoch(&self) -> Option<u64> {
        self.state.map(|(epoch, _)| epoch).or(self.opened)
    }

    /// cladefs: whether a reader may act on the progress it holds (rule `states_trusted`, doc-33):
    /// not while a take is mid-way, the record's epoch past the one opened, when a late state of
    /// the epoch taken over (a drop, a share, never counted) may be newer than what its taker
    /// carries. A terminal cell's (deleted, shredded) is no take mid-way.
    pub fn trusted(&self) -> bool {
        !crate::rules().states_trusted || !self.mid_take()
    }

    /// cladefs: whether a take of the cell is mid-way (doc-33): a live record whose epoch is past
    /// the one opened, its taker's first state yet to land. A terminal cell's (deleted, shredded)
    /// is never mid-take.
    pub fn mid_take(&self) -> bool {
        !self.deleted()
            && !self.shredded
            && self.opened_epoch().is_some_and(|opened| opened != self.epoch)
    }

    /// The epoch of the writer of segment `segment`, if the head names it.
    pub fn epoch_of(&self, segment: u64) -> Option<u64> {
        if segment >= self.end {
            return None;
        }
        let run = self.runs.partition_point(|&(from, _)| from <= segment);
        run.checked_sub(1).map(|run| self.runs[run].1)
    }

    /// The segments the head names from `segment` on, each by its number and its writer's epoch:
    /// those of its runs, each to the next's first or its end. A decoded state's runs name every
    /// segment to its end ([`EpochState::decode`], board 8545).
    pub fn segments(&self, segment: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let end = self.end;
        let next = self.runs.iter().skip(1).map(|&(from, _)| from).chain(std::iter::once(end));
        self.runs.iter().zip(next).flat_map(move |(&(from, epoch), to)| {
            (from.max(segment)..to.min(end)).map(move |segment| (segment, epoch))
        })
    }

    /// The key of segment `segment` of `cell`, if the head names it.
    pub fn segment(&self, cell: CellId, segment: u64) -> Option<String> {
        self.epoch_of(segment).map(|epoch| self::segment(cell, segment, epoch))
    }

    /// The key of `cell`'s newest checkpoint, if it has one.
    pub fn checkpoint(&self, cell: CellId) -> Option<String> {
        self.checkpoint.map(|(segment, epoch)| self::checkpoint(cell, segment, epoch))
    }

    /// The head with the segments of the writer of `epoch` to `end` named too: the next ones its
    /// writer acknowledges.
    pub fn holding(mut self, epoch: u64, end: u64) -> Self {
        if end > self.end {
            if self.runs.last().is_none_or(|&(_, last)| last != epoch) {
                self.runs.push((self.end, epoch));
            }
            self.end = end;
        }
        self
    }

    /// cladefs: the head with the versions cut at the ends of the segments `cuts` names, each by
    /// its number, named too, in order (doc-18, TASK-476): each after the versions named, and its
    /// window, if it asks for one, keeping it and the newest before it alone.
    pub fn naming<'a>(mut self, cuts: impl IntoIterator<Item = (u64, &'a NewVersion)>) -> Self {
        for (at, cut) in cuts {
            if self.version(cut.id).is_some() {
                continue;
            }
            let NewVersion { id, keep_last } = *cut;
            let epoch = self.epoch_of(at).unwrap_or(self.epoch);
            self.versions.push(Version { id, at, epoch, shared: false });
            if let Some(keep) = keep_last {
                let keep = usize::try_from(keep).unwrap_or(usize::MAX).max(1);
                let dropped = self.versions.len().saturating_sub(keep);
                self.versions.drain(..dropped);
            }
        }
        self
    }

    /// cladefs: the version of ID `id` it names, if it does.
    pub fn version(&self, id: u64) -> Option<&Version> {
        self.versions.iter().find(|version| version.id == id)
    }

    /// cladefs: the head naming none of the versions `ids` names.
    pub fn without(mut self, ids: &BTreeSet<u64>) -> Self {
        self.versions.retain(|version| !ids.contains(&version.id));
        self
    }

    /// cladefs: the head with its version of ID `id` shared, if `shared`, or no longer: other
    /// tenants' cells may fork it while it is (doc-7, Shared versions).
    pub fn sharing(mut self, id: u64, shared: bool) -> Self {
        for version in self.versions.iter_mut().filter(|version| version.id == id) {
            version.shared = shared;
        }
        self
    }
}

/// cladefs: a reference's bytes ([`reference`]): the format of the bucket's objects, first, as a
/// record's, and the fork's owner, its child's ([`Child::owner`], a clone's its restore's): unique
/// to the fork, so that every writer of it writes the same, a writable fork's host, its parent's
/// writers and its parent's deletion alike, and a create landed though its answer was lost is taken
/// for its own (TASK-395.3). What the collector keeps by is the key alone; nothing reads them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct Reference {
    pub format: u32,
    pub owner: u64,
}

impl Reference {
    /// The reference of the fork whose child's owner is `owner` (tests only: production callers
    /// must pass the bucket's storage-gated format via [`Reference::of_format`], board 15048).
    #[cfg(any(test, feature = "testing"))]
    pub fn of(owner: u64) -> Self {
        Self::of_format(owner, FORMAT.current)
    }

    /// The reference of `owner` tagged with bucket layout version `format`.
    pub const fn of_format(owner: u64, format: u32) -> Self {
        Self { format, owner }
    }

    /// Decodes a reference object, checking its format version against [`FORMAT`] (doc-28, board
    /// 10038).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, crate::Error> {
        let format: u32 = decode(bytes.get(..4).unwrap_or(bytes))?;
        FORMAT.check(format).map_err(|_| crate::Error::BucketFormat(format))?;
        decode(bytes)
    }
}

/// cladefs: a mirror's state at [`mirror`] (board 9498): `Copying { owner }` while a mirror
/// run owns the marker slot and is copying objects (unmarked), transitioned conditionally
/// (`PutMode::Update`) to `Marked` once every object is copied so a marker write landing past
/// `PIN_STALE` cannot mark a copy another run took over or B's collector deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub enum MirrorState {
    Copying { owner: u64 },
    Marked,
}

/// cladefs: a mirror's object's bytes ([`mirror`], TASK-633.8, board 6017, board 9498): its format
/// version and [`MirrorState`]; the checkpoint epoch is carried directly in `Origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct Mirror {
    pub format: u32,
    pub state: MirrorState,
}

impl Mirror {
    #[cfg(any(test, feature = "testing"))]
    pub const NOW: Self = Self { format: FORMAT.current, state: MirrorState::Marked };

    pub const fn marked_as(format: u32) -> Self {
        Self { format, state: MirrorState::Marked }
    }

    #[cfg(any(test, feature = "testing"))]
    pub const fn copying(owner: u64) -> Self {
        Self::copying_as(owner, FORMAT.current)
    }

    pub const fn copying_as(owner: u64, format: u32) -> Self {
        Self { format, state: MirrorState::Copying { owner } }
    }

    pub const fn is_marked(&self) -> bool {
        matches!(self.state, MirrorState::Marked)
    }

    /// Decodes a mirror object, checking its format version against [`FORMAT`].
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, crate::Error> {
        let format: u32 = decode(bytes.get(..4).unwrap_or(bytes))?;
        FORMAT.check(format).map_err(|_| crate::Error::BucketFormat(format))?;
        decode(bytes)
    }
}

/// cladefs: a reference's mark's bytes ([`retired`]): the format of the bucket's objects alone, the
/// same whoever writes it. What a pass deletes by is its key alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct Retired {
    pub format: u32,
}

impl Retired {
    #[cfg(any(test, feature = "testing"))]
    pub const NOW: Self = Self { format: FORMAT.current };

    pub const fn of_format(format: u32) -> Self {
        Self { format }
    }

    /// Decodes a retired-reference mark, checking its format version against [`FORMAT`] (doc-28,
    /// board 10038).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, crate::Error> {
        let format: u32 = decode(bytes.get(..4).unwrap_or(bytes))?;
        FORMAT.check(format).map_err(|_| crate::Error::BucketFormat(format))?;
        decode(bytes)
    }
}

pub fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    bincode::serialize(value).expect("objects serialize")
}

/// Decodes a bincode-encoded bucket object, refusing trailing bytes.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, crate::Error> {
    let options = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len() as u64)
        .reject_trailing_bytes();
    options.deserialize(bytes).map_err(|error| crate::Error::Corrupt(error.to_string()))
}

/// Encodes `value` prefixed with the current bucket layout version (tests only: production callers
/// must use [`encode_versioned_as`] with the bucket's storage-gated format, board 15048).
#[cfg(any(test, feature = "testing"))]
pub fn encode_versioned<T: Serialize>(value: &T) -> Vec<u8> {
    encode_versioned_as(value, FORMAT.current)
}

/// Encodes `value` prefixed with bucket layout version `format` (doc-28).
pub fn encode_versioned_as<T: Serialize>(value: &T, format: u32) -> Vec<u8> {
    let mut bytes = format.to_le_bytes().to_vec();
    bincode::serialize_into(&mut bytes, value).expect("objects serialize");
    bytes
}

/// Splits and checks a leading [`FORMAT`] version prefix on immutable framed-object footers and
/// checkpoint appendices.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn check_version(bytes: &[u8]) -> Result<&[u8], crate::Error> {
    check_version_of(bytes, FORMAT)
}

/// [`check_version`], of the versions `read`: the converter of an older bucket's
/// ([`crate::upgrade`]), and otherwise [`FORMAT`]'s.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn check_version_of(bytes: &[u8], read: formats::Format) -> Result<&[u8], crate::Error> {
    let (version, rest) =
        bytes.split_first_chunk::<4>().ok_or_else(|| crate::Error::Corrupt("no version".into()))?;
    let format = u32::from_le_bytes(*version);
    read.check(format).map_err(|_| crate::Error::BucketFormat(format))?;
    Ok(rest)
}

/// Decodes a version-prefixed immutable framed-object footer written by [`encode_versioned`],
/// checking its version against [`FORMAT`] and refusing trailing bytes.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn decode_versioned<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, crate::Error> {
    decode(check_version(bytes)?)
}

pub use extent_frame::{Frame, PART, TRAILER, crc};

/// How a writer encrypts what it frames: under its cell's DEK, the newest, and which it is
/// ([`crate::keys::Ring::encrypting`], TASK-411.3). Nothing is framed in the clear (TASK-411.28).
#[cfg(any(feature = "full", feature = "wasm-client"))]
pub type EncryptionKey<'a> = (&'a extent_frame::Secret, extent_frame::KeyId);

/// cladefs: borrowed or owned encryption key accepted by framing helpers so revocable `Ring`s can
/// hand out owned `Arc<Secret>` keys without breaking borrowed callers (TASK-637, board 2704).
#[cfg(any(feature = "full", feature = "wasm-client"))]
pub trait KeyArg {
    fn as_key(&self) -> EncryptionKey<'_>;
}

#[cfg(any(feature = "full", feature = "wasm-client"))]
impl KeyArg for (&extent_frame::Secret, extent_frame::KeyId) {
    fn as_key(&self) -> EncryptionKey<'_> {
        (self.0, self.1)
    }
}

#[cfg(any(feature = "full", feature = "wasm-client"))]
impl KeyArg for (std::sync::Arc<extent_frame::Secret>, extent_frame::KeyId) {
    fn as_key(&self) -> EncryptionKey<'_> {
        (&self.0, self.1)
    }
}

#[cfg(any(feature = "full", feature = "wasm-client"))]
impl KeyArg for &(std::sync::Arc<extent_frame::Secret>, extent_frame::KeyId) {
    fn as_key(&self) -> EncryptionKey<'_> {
        (&self.0, self.1)
    }
}

/// The bytes of an object of `data` and `footer`, framed (`extent_frame`): the data's parts,
/// compressed, the footer, the table of where the parts are, then the [`TRAILER`]. cladefs:
/// encrypted as `encrypting` says (TASK-411.3).
#[cfg(any(feature = "full", feature = "wasm-client"))]
pub fn with_footer<T: Serialize>(data: &[u8], footer: &T, encrypting: impl KeyArg) -> Vec<u8> {
    extent_frame::framed(data, &encode(footer), encrypting.as_key())
}

/// cladefs: the versioned footer of a segment's object (tests only: production callers must use
/// [`encode_segment_footer_as`] with the bucket's storage-gated format, board 15048).
#[cfg(any(test, feature = "testing"))]
pub fn encode_segment_footer(footer: &Footer) -> Vec<u8> {
    encode_segment_footer_as(footer, FORMAT.current)
}

/// cladefs: the versioned footer of a segment's object tagged with bucket layout version `format`.
pub fn encode_segment_footer_as(footer: &Footer, format: u32) -> Vec<u8> {
    footer.encode(format)
}

/// cladefs: decodes a versioned segment footer, checking its version against
/// [`FORMAT`].
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn decode_segment_footer(bytes: &[u8]) -> Result<Footer, crate::Error> {
    Ok(Footer::decode(bytes, FORMAT)?)
}

/// cladefs: [`own_extent_footer_as`] of this build's version, for tests.
#[cfg(any(test, feature = "testing"))]
pub fn own_extent_footer(extent: ExtentId) -> Vec<u8> {
    own_extent_footer_as(extent, FORMAT.current)
}

/// cladefs: the footer of an extent stored on its own, of bucket layout version `format`.
pub fn own_extent_footer_as(extent: ExtentId, format: u32) -> Vec<u8> {
    encode_versioned_as(&extent, format)
}

/// cladefs: decodes the versioned footer of an extent stored on its own, checking its version
/// against [`FORMAT`].
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn decode_own_extent_footer(bytes: &[u8]) -> Result<ExtentId, crate::Error> {
    let extent: ExtentId = decode_versioned(bytes)?;
    if extent.sequence == u64::MAX {
        return Err(crate::Error::Corrupt(format!(
            "own extent footer names last sequence {extent:?}"
        )));
    }
    Ok(extent)
}

/// cladefs: the object of `extent`, stored on its own, of `data`: its footer names it and its
/// bucket layout version, so that one copied to another key, encrypted, is refused (TASK-411.3,
/// doc-28, board 10038), encrypted as `encrypting` says.
#[cfg(all(feature = "full", any(test, feature = "testing")))]
pub fn own_extent(extent: ExtentId, data: &[u8], encrypting: impl KeyArg) -> Vec<u8> {
    own_extent_as(extent, data, encrypting, FORMAT.current)
}

/// cladefs: like [`own_extent`], tagging the own-extent footer with bucket layout `format`
/// (doc-28, board 15048).
#[cfg(any(feature = "full", feature = "wasm-client"))]
pub fn own_extent_as(
    extent: ExtentId,
    data: &[u8],
    encrypting: impl KeyArg,
    format: u32,
) -> Vec<u8> {
    extent_frame::framed(data, &own_extent_footer_as(extent, format), encrypting.as_key())
}

/// The data of a whole object [`with_footer`] made, checked against its CRCs, by a reader holding
/// `keys` (TASK-411.3): none of an object encrypted under a key not of them
/// ([`crate::Error::NoKey`]).
pub fn data_under(bytes: &[u8], keys: &dyn extent_frame::Keys) -> Result<Vec<u8>, crate::Error> {
    Ok(extent_frame::data(bytes, keys)?)
}

impl Segment {
    /// Its object (tests only: production callers must use [`Segment::encode_as`] with the
    /// bucket's storage-gated format, board 15048).
    #[cfg(all(feature = "full", any(test, feature = "testing")))]
    pub fn encode(&self, encrypting: impl KeyArg) -> Vec<u8> {
        self.encode_as(encrypting, FORMAT.current)
    }

    /// Its object tagged with bucket layout version `format` (doc-28, board 15048).
    #[cfg(any(feature = "full", feature = "wasm-client"))]
    pub fn encode_as(&self, encrypting: impl KeyArg, format: u32) -> Vec<u8> {
        extent_frame::framed(
            &self.data,
            &encode_segment_footer_as(&self.footer, format),
            encrypting.as_key(),
        )
    }

    /// The footer of a segment's object, checked against its CRC and [`FORMAT`].
    pub fn footer(bytes: &[u8]) -> Result<Footer, crate::Error> {
        Self::footer_under(bytes, &extent_frame::NoKeys)
    }

    /// The footer of a segment's object, checked against its MAC under `keys` and [`FORMAT`].
    pub fn footer_under(
        bytes: &[u8],
        keys: &dyn extent_frame::Keys,
    ) -> Result<Footer, crate::Error> {
        let footer = decode_segment_footer(extent_frame::footer(bytes, keys)?)?;
        let frame = extent_frame::Frame::of(bytes)?;
        footer.validate_runs_within(frame.data_len)?;
        Ok(footer)
    }
}
