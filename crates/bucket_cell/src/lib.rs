// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs's own: cells kept in object storage (backlog doc-7, TASK-28).
//!
//! A cell is a VM's filesystem: extents its guest wrote, in segments whose footers say what
//! each commit did, with checkpoints of its index. A writer takes the cell's head; its segments,
//! numbered without gaps, are at keys naming its epoch, and count once a GET finds the head its
//! taking still, so a writer taken over can add nothing to the cell. Forks record the version they
//! were made of, and inherit the parent's extents without copying them. The collector deletes what
//! no live cell can reach, and a writer what its own cell no longer needs. The collector compacts
//! nothing and holds no key: writers relocate what their cells keep (doc-27).
//!
//! The object store is anything with conditional writes ([`Bucket`]): S3 and GCS through the
//! `object_store` crate ([`object_bucket::ObjectBucket`]) over cladefs's HTTP client ([`client`]),
//! a directory of the host's ([`local`]), and in tests a simulation that delays, reorders and fails
//! requests.

// Every unsafe block says why it is sound, other threads included (TASK-444.4).
#![deny(clippy::undocumented_unsafe_blocks)]

/// cladefs: a step of the protocol, which the failpoint of its name fails (the `fail` crate's,
/// TASK-44.10): the function it is in returns an error there, or whatever a test set the failpoint
/// to do happens. Nothing without the crate's `failpoints` feature, which `cladefs/failpoints`
/// turns on.
macro_rules! failpoint {
    ($name:literal) => {{
        fail::fail_point!($name, |_| Err($crate::Error::Read(format!("failpoint {}", $name))));
        #[cfg(all(
            feature = "full",
            falsim_cov,
            target_os = "linux",
            not(any(test, feature = "testing"))
        ))]
        if $crate::buggify::fails_named($name, 0.10) {
            return Err($crate::Error::Read(format!("buggify failpoint {}", $name)));
        }
    }};
}

// cladefs: tests' features, which a measurement must not have: the fail crate's failpoints, whoever
// turned them on (`cladefs/failpoints`, or a dev-dependency's), each `fail_point!` of this crate's,
// local_cell's and cladefs's then looking its name up in the fail crate's registry, under its lock;
// and this crate's `testing`, whose protocol rules are a thread's, looked up at each step. A build
// without debug assertions is the release profile's, which measurements are made with; tests'
// are not (the dev and sim profiles have them). Here, as this is the lowest of the crates with
// failpoints, which every other with them depends on. A package's examples build with its
// dev-dependencies, and cladefs's own turn its failpoints on: cladefs's examples were measured with
// them, until they were cladefs_examples' (TASK-320; local_cell's audit is TASK-303).
const _: () = assert!(
    cfg!(debug_assertions) || !fail::has_failpoints(),
    "the fail crate's failpoints in a release build, which measures with them: build cladefs's \
     examples as cladefs_examples' (`-p cladefs_examples`), a package alone (`-p PACKAGE`), not across \
     the workspace, and a daemon with failpoints in the sim profile (`--profile sim`) (TASK-320)"
);
#[cfg(all(feature = "testing", not(debug_assertions)))]
compile_error!(
    "bucket_cell's `testing` in a release build, which measures with it: build the package alone \
     (`-p PACKAGE`), not across the workspace, whose dev-dependencies turn it on (TASK-320)"
);

#[cfg(feature = "full")]
pub mod any_bucket;
#[cfg(feature = "full")]
pub mod batch;
pub mod bucket;
#[cfg(feature = "full")]
pub mod bucket_kms;
#[cfg(feature = "full")]
pub mod buggify;
#[cfg(feature = "full")]
pub mod cache;
pub mod cell;
pub mod checkpoint;
#[cfg(feature = "full")]
pub mod cleanup;
#[cfg(feature = "full")]
pub mod client;
#[cfg(feature = "full")]
pub mod clock;
#[cfg(all(feature = "full", madsim))]
pub mod clouds;
pub mod collector;
#[cfg(feature = "full")]
pub mod direct;
pub mod epochs;
pub mod events;
pub mod evidence;
#[cfg(all(feature = "full", any(test, feature = "testing")))]
#[cfg(not(madsim))]
pub mod fault_proxy;
#[cfg(feature = "full")]
pub mod faults;
#[cfg(feature = "full")]
pub mod fetch;
pub mod gates;
pub mod gc_metrics;
#[cfg(feature = "full")]
pub(crate) mod gcs;
#[cfg(all(feature = "full", any(test, feature = "testing")))]
pub mod gcs_server;
#[cfg(all(test, feature = "full"))]
mod golden;
pub mod head;
#[cfg(all(test, feature = "full"))]
mod heap;
#[cfg(feature = "full")]
pub mod host;
#[cfg(feature = "full")]
pub mod host_disk;
pub mod host_lease;
pub mod metadata;
pub mod reader_pin;
pub mod refs;
pub mod spec_trace;
pub mod states;
#[cfg(feature = "full")]
pub mod upgrade;
#[cfg(feature = "full")]
pub mod wal_loss;
#[cfg(target_arch = "wasm32")]
use getrandom as _;
#[cfg(feature = "full")]
pub use host::Host;

pub mod identity;
mod key_records;
#[cfg(feature = "full")]
pub mod keys;
#[cfg(all(feature = "wasm-client", not(feature = "full")))]
pub mod keys {
    //! Pure-Rust key wrapping and [`Ring`] implementation for `wasm-client` builds without OS
    //! KMS/tokio dependencies (board 15939). Wire format and key derivation match `crate::keys`
    //! identically.
    use crate::Error;
    pub use crate::key_records::{Dek, FIRST, InheritedDek, Kek};
    use crate::layout::CellId;
    use extent_frame::{KeyId, Keys, Secret};
    use extent_keys::{SALT_LEN, Salt};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::{Arc, OnceLock, RwLock};

    const DEK_INFO: &[u8] = b"cladefs dek wrap";
    const INHERITED_INFO: &[u8] = b"cladefs inherited dek wrap";

    fn wrapping_key(kek: &Secret, cell: CellId, generation: u32) -> Secret {
        let place = [
            &cell.tenant.to_le_bytes()[..],
            &cell.id.to_le_bytes(),
            &cell.id.to_le_bytes(),
            &generation.to_le_bytes(),
        ]
        .concat();
        kek.derive(&Salt([0; SALT_LEN]), &[DEK_INFO, &place])
    }

    pub fn wrap_dek(
        (kek, kek_generation): (&Secret, u32),
        cell: CellId,
        generation: u32,
        dek: &Secret,
    ) -> Dek {
        let wrapped = wrapping_key(kek, cell, generation).wrap(dek);
        Dek { generation, kek: kek_generation, wrapped }
    }

    pub fn unwrap_dek(kek: &Secret, cell: CellId, dek: &Dek) -> Result<Secret, Error> {
        wrapping_key(kek, cell, dek.generation).unwrap(&dek.wrapped).map_err(|err| {
            Error::Corrupt(format!("cell {cell}'s DEK of generation {}: {err}", dek.generation))
        })
    }

    fn inherited_key(kek: &Secret, holder: CellId, of: CellId, generation: u32) -> Secret {
        let place = |cell: CellId| {
            [cell.tenant.to_le_bytes(), cell.id.to_le_bytes(), cell.id.to_le_bytes()].concat()
        };
        let places = [place(holder), place(of), generation.to_le_bytes().to_vec()].concat();
        kek.derive(&Salt([0; SALT_LEN]), &[INHERITED_INFO, &places])
    }

    pub fn wrap_inherited(
        (kek, kek_generation): (&Secret, u32),
        holder: CellId,
        of: CellId,
        generation: u32,
        dek: &Secret,
    ) -> InheritedDek {
        let wrapped = inherited_key(kek, holder, of, generation).wrap(dek);
        InheritedDek { cell: of, dek: Dek { generation, kek: kek_generation, wrapped } }
    }

    pub fn unwrap_inherited(
        kek: &Secret,
        holder: CellId,
        inherited: &InheritedDek,
    ) -> Result<Secret, Error> {
        let InheritedDek { cell, dek } = inherited;
        inherited_key(kek, holder, *cell, dek.generation).unwrap(&dek.wrapped).map_err(|err| {
            Error::Corrupt(format!(
                "cell {holder}'s DEK of cell {cell}, generation {}: {err}",
                dek.generation
            ))
        })
    }

    #[derive(Debug, Default)]
    struct RingState {
        deks: HashMap<KeyId, Arc<Secret>>,
        places: HashMap<u64, CellId>,
        encrypted: BTreeSet<u64>,
        encrypting: Option<KeyId>,
        revoked: bool,
    }

    #[derive(Debug, Default)]
    pub struct Ring {
        state: RwLock<Arc<RingState>>,
    }

    pub struct RingView {
        state: Arc<RingState>,
        cell: u64,
    }

    impl Keys for RingView {
        fn dek(&self, id: KeyId) -> Option<&Secret> {
            if self.state.revoked || id.cell != self.cell {
                return None;
            }
            self.state.deks.get(&id).map(Arc::as_ref)
        }

        fn encrypted(&self) -> bool {
            !self.state.deks.is_empty() || !self.state.encrypted.is_empty()
        }
    }

    impl Ring {
        pub fn keyless() -> Arc<Self> {
            Arc::new(Self::default())
        }

        pub(crate) fn keyless_ref() -> &'static Self {
            // Process-wide immutable empty ring shared across keyless callers (zero mutable state).
            static KEYLESS: OnceLock<Ring> = OnceLock::new();
            KEYLESS.get_or_init(Ring::default)
        }

        pub fn from_deks(
            deks: Vec<(CellId, u32, Secret)>,
            mut encrypted: BTreeSet<u64>,
            encrypting: Option<KeyId>,
        ) -> Arc<Self> {
            let mut state = RingState { encrypting, ..RingState::default() };
            for (cell, generation, secret) in deks {
                encrypted.insert(cell.id);
                state.places.insert(cell.id, cell);
                state.deks.insert(KeyId { cell: cell.id, generation }, Arc::new(secret));
            }
            state.encrypted = encrypted;
            Arc::new(Self { state: RwLock::new(Arc::new(state)) })
        }

        pub fn clone_deks(&self) -> Vec<(CellId, u32, Secret)> {
            let state = self.state.read().unwrap();
            if state.revoked {
                return Vec::new();
            }
            state
                .deks
                .iter()
                .filter_map(|(id, secret)| {
                    let cell = *state.places.get(&id.cell)?;
                    Some((cell, id.generation, Secret::from_bytes(secret.expose())))
                })
                .collect()
        }

        pub fn is_empty(&self) -> bool {
            let state = self.state.read().unwrap();
            state.deks.is_empty() && state.encrypted.is_empty()
        }

        pub fn is_revoked(&self) -> bool {
            self.state.read().unwrap().revoked
        }

        pub fn revoke(&self) {
            let mut state = self.state.write().unwrap();
            let encrypted = state.encrypted.clone();
            let places = state.places.clone();
            *state =
                Arc::new(RingState { encrypted, places, revoked: true, ..RingState::default() });
        }

        pub fn of(&self, cell: u64) -> RingView {
            RingView { state: self.state.read().unwrap().clone(), cell }
        }

        pub fn try_encrypting(&self) -> Result<(Arc<Secret>, KeyId), Error> {
            let state = self.state.read().unwrap();
            if state.revoked {
                return Err(Error::Kms("key ring revoked".to_owned()));
            }
            let id = state
                .encrypting
                .ok_or_else(|| Error::Kms("a reader's ring encrypts nothing".to_owned()))?;
            let dek = state
                .deks
                .get(&id)
                .cloned()
                .ok_or_else(|| Error::Kms("key ring revoked".to_owned()))?;
            Ok((dek, id))
        }

        pub fn encrypting(&self) -> (Arc<Secret>, KeyId) {
            self.try_encrypting().expect("a writer's ring holds the key it encrypts under")
        }

        pub fn encrypting_as(&self, cell: u64) -> Option<(Arc<Secret>, KeyId)> {
            let state = self.state.read().unwrap();
            if state.revoked {
                return None;
            }
            let generation =
                state.deks.keys().filter(|id| id.cell == cell).map(|id| id.generation).max()?;
            let id = KeyId { cell, generation };
            Some((state.deks.get(&id)?.clone(), id))
        }

        pub fn encrypts(&self) -> bool {
            self.state.read().unwrap().encrypting.is_some()
        }
    }

    pub fn shredded(cell: CellId) -> Error {
        Error::Kms(format!("cell {cell} was shredded"))
    }
}
#[cfg(not(any(feature = "full", feature = "wasm-client")))]
pub mod keys {
    //! Minimal keyless types used by `Head`, `head`, and `recovery` in pure-Rust `keyless-gc`
    //! builds without `aws-lc` or KMS backends.
    use crate::Error;
    pub use crate::key_records::{Dek, FIRST, InheritedDek, Kek};
    use crate::layout::CellId;
    use extent_frame::{KeyId, Keys, Secret};
    use std::sync::Arc;

    #[derive(Debug, Default)]
    pub struct Ring;

    pub struct RingView;

    impl Keys for RingView {
        fn dek(&self, _id: KeyId) -> Option<&Secret> {
            None
        }
    }

    impl Ring {
        pub fn keyless() -> Arc<Self> {
            Arc::new(Self)
        }

        pub(crate) fn keyless_ref() -> &'static Self {
            &Self
        }

        pub fn is_empty(&self) -> bool {
            true
        }

        pub fn is_revoked(&self) -> bool {
            false
        }

        pub fn of(&self, _cell: u64) -> RingView {
            RingView
        }
    }

    pub fn shredded(cell: CellId) -> Error {
        Error::Kms(format!("cell {cell} was shredded"))
    }
}
pub mod layout;
pub mod lifecycle;
#[cfg(feature = "full")]
pub mod local;
#[cfg(feature = "full")]
pub mod lru;
pub mod object;
#[cfg(feature = "full")]
pub mod object_bucket;
pub mod objectid;
pub mod passed;
#[cfg(feature = "full")]
pub mod peer;
pub mod record;
pub mod recovery;
#[cfg(all(feature = "full", any(test, feature = "testing")))]
#[cfg(not(madsim))]
pub mod s3_server;
#[cfg(all(feature = "full", any(test, feature = "testing")))]
pub mod samples;
#[cfg(feature = "full")]
pub mod sweep;
#[cfg(feature = "full")]
pub mod trace;
#[cfg(feature = "full")]
pub mod wal;
#[cfg(feature = "full")]
pub mod writer;

#[cfg(all(feature = "full", any(test, feature = "testing")))]
pub mod testing;

#[cfg(feature = "full")]
pub use batch::{Commit, SegmentBuilder};
pub use bucket::Bucket;
/// The bytes a [`Bucket`] writes: shared, so that a write tried again holds them once.
pub use bytes::Bytes;
#[cfg(feature = "full")]
pub use fetch::read;
pub use layout::Location;
pub use recovery::{Recovered, State, recover};
#[cfg(feature = "full")]
pub use wal::{Rebased, TakenCell, Wal};
#[cfg(feature = "full")]
pub use writer::{Body, MAX_BODY_EIO_RETRIES, Objects, Reading, Unread, Writer};

/// Extent IDs' sequence numbers carry the epoch of the writer that minted them above this bit,
/// so that a writer never mints an ID one before it minted, even one whose upload landed after it
/// took over.
pub const EPOCH_SHIFT: u32 = 40;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Another writer took the cell over.
    #[error("another writer took the cell")]
    Fenced,
    #[error("the cell was deleted")]
    Deleted,
    /// A later placement, whose fencing token is higher, holds the cell's head: this one, cut off
    /// from it, takes it back no more (TASK-39.7).
    #[error("a later placement holds the cell")]
    Stale,
    #[error("no such cell")]
    NoCell,
    /// A fork's child has a record naming another origin: another cell has the ID the fork's
    /// guest gave it, which that cell took while the fork was made (TASK-79.82). The fork failed;
    /// its parent's cell is as sound as before.
    #[error("cell {0} has another origin")]
    IdTaken(layout::CellId),
    /// Something a cell needs is gone.
    #[error("lost: {0}")]
    Lost(String),
    #[error("corrupt: {0}")]
    Corrupt(String),
    /// cladefs: an object's data, encrypted under a DEK its reader doesn't hold (TASK-411.2): its
    /// key unwrapped by none, or revoked (TASK-411.6).
    #[error("{}", extent_frame::Error::NoKey(*.0))]
    NoKey(extent_frame::KeyId),
    /// cladefs: what a KMS refused, naming the tenant whose KEK was asked for (TASK-411.3): its KEK
    /// revoked or destroyed, none there, or the KMS failed.
    #[error("{0}")]
    Kms(String),
    /// cladefs: `cell` inherits from `from`, of another cell, whose objects are encrypted, and its
    /// record holds not `from`'s keys (TASK-411.4): it was given its own without them. A fork so
    /// is refused before anything of it is made (`keys::inheriting`).
    #[error(
        "cell {cell} inherits from cell {from}, of another cell, whose objects are \
         encrypted, and its record holds not their keys"
    )]
    Inherited { cell: layout::CellId, from: layout::CellId },
    /// The cell's record says its objects are of a format version this build doesn't read
    /// (doc-28, board 10038).
    #[error("cell {cell}: {}", formats::Refused { format: layout::FORMAT, found: *.format })]
    Format { cell: layout::CellId, format: u32 },
    /// What a writer was to upload, it could not read where it is kept: a cell's file.
    #[error("reading {0}")]
    Read(String),
    /// Another writer's commits moved the cell on from the host's write-ahead log's: the cell's
    /// last commit is neither one of the log's nor the one the log started from. Its commits were
    /// never acknowledged, and no writer puts them after another's: the cell opens only once
    /// `cladefsctl take` drops the log (doc-14, Opening a cell).
    #[error("another writer's commits moved the cell on from the write-ahead log's")]
    Diverged,
    /// cladefs: the cell's head names a backup peer that may still hold acknowledged commits not
    /// yet uploaded to object storage (`docs/design/peer-wal.md`). A host that can't recover them
    /// from it refuses to take the cell over unless told to drop them (`force_drop_wal`).
    #[error(
        "cell {cell} has un-uploaded commits on backup peer {wal}; wait for that peer to come \
         back, or pass force_drop_wal to drop them"
    )]
    WalHeld { cell: layout::CellId, wal: layout::WalId },
    /// cladefs: as [`Error::WalHeld`], but the backup peer is live with a fresh incarnation (it
    /// restarted and wiped its process-scoped NVMe WAL), so waiting will never recover the tail.
    #[error(
        "cell {cell} has un-uploaded commits on backup peer {wal}, which restarted with a new \
         incarnation; pass force_drop_wal to drop them"
    )]
    WalRestarted { cell: layout::CellId, wal: layout::WalId },
    /// cladefs: as [`Error::WalRestarted`], but the backup peer runs on, and has nothing of the cell
    /// any more, which a fault alone explains (board 20613): waiting will never recover the tail.
    #[error(
        "cell {cell} has un-uploaded commits on backup peer {wal}, which no longer has them; pass \
         force_drop_wal to drop them"
    )]
    WalGone { cell: layout::CellId, wal: layout::WalId },
    /// cladefs: as [`Error::WalHeld`], but the backup peer is there, and answered that it can't
    /// give what it holds, for `why`, which may still be transient (e.g. a local disk read error).
    #[error(
        "cell {cell} has un-uploaded commits on backup peer {wal}, which can't give them: {why}; \
         pass force_drop_wal to drop them"
    )]
    WalUnreadable { cell: layout::CellId, wal: layout::WalId, why: String },
    /// cladefs: the cell's commits are kept by a backup peer (`Fsync::Wal`) but the taking host has
    /// none configured (review 899 #5292). Refused before taking the head, so that such a host never
    /// fences an active writer or clears `Record::wal_peer`.
    #[error("cell {cell} requires a backup peer, which this host has none of")]
    WalUnavailable { cell: layout::CellId },
    /// cladefs: the cell is of another kind, this one: a cell has one (doc-20).
    #[error("the cell is of kind {0}")]
    OtherKind(&'static str),
    /// cladefs: another's taking raced this: it found the head's keys changed from those it made
    /// what it gives for ([`head::Given`]), another's taking giving them first, and its keys are
    /// made anew; a trusted read found its cell's take mid-way still ([`states::trusted_waiting`]);
    /// or a read of the head found takes landing between its reads of the record and its states,
    /// time after time ([`head::read`], board 16361).
    #[error("another's taking of the cell raced this")]
    Raced,
    /// cladefs: a fork of a version to a cell of another tenant's than the version's cell's, which
    /// its head doesn't say is shared ([`layout::Version::shared`], TASK-395.7), nor is the default
    /// tenant's ([`layout::DEFAULT_TENANT`]).
    #[error("cell {0}'s version is another tenant's, not shared")]
    NotShared(layout::CellId),
    /// cladefs: a reference of an ephemeral cell of a host whose incarnation, this one, was
    /// decommissioned (board 8519, [`layout::decommissioned`]): taken back, refused. The host's
    /// ephemeral cells' references are retired; it must stop forking them, and its operator
    /// start it again of a new incarnation.
    #[error("incarnation {} was decommissioned", base32_id::Short(*.0))]
    Decommissioned(u64),
    /// cladefs: a version's read evidence of a format version this build doesn't read
    /// ([`layout::FORMAT`], TASK-702.2, doc-28): its reader skips it.
    #[error("read evidence: {}", formats::Refused { format: layout::FORMAT, found: *.0 })]
    EvidenceFormat(u32),
    /// cladefs: a pass of the collector over a cell left it to another pass, as the cell's lease
    /// said ([`passed::CollectorLease`], TASK-395.5): nothing failed.
    #[error("the cell is left to another pass of the collector, which {0}")]
    Left(Left),
    /// cladefs: a request the bucket refuses for good, retried no more (board 5861): its
    /// credentials not let in, or the request itself refused.
    #[error("the bucket refuses {0}")]
    Refused(bucket::Refused),
    /// cladefs: an object in the bucket says a format version this build doesn't read
    /// ([`layout::FORMAT`], TASK-633.9, doc-28).
    #[error("the bucket: {}", formats::Refused { format: layout::FORMAT, found: *.0 })]
    BucketFormat(u32),
    /// cladefs: the bucket's metadata, or the bucket for want of any, is refused
    /// ([`gates::metadata`]).
    #[error(transparent)]
    Metadata(#[from] metadata::Refusal),
    /// cladefs: this build doesn't write the bucket at its storage version, or ratchet it to the
    /// one asked for (doc-28, [`gates`]).
    #[error(transparent)]
    Gates(#[from] formats::GateError),
    /// cladefs: the bucket the registry records as this number's is another: of the number found
    /// in its identity, or none (TASK-633.3).
    #[error("the bucket recorded as bucket {number} is {}", match found {
        Some(found) => format!("bucket {found}, or another bucket {number}"),
        None => "no bucket".to_owned(),
    })]
    Mismatched { number: u16, found: Option<u16> },
}

/// cladefs: why a pass of the collector left its cell to another ([`Error::Left`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Left {
    /// Another pass holds the cell's lease, unexpired.
    #[error("holds it")]
    Held,
    /// Another pass over the cell ended since the pass's sweep began.
    #[error("went over it since this sweep began")]
    Swept,
    /// cladefs: the cell's record changed between the pass's reads of it, before and after its
    /// states (doc-33, rule `collector_reread`): a take, a deletion or a shred landed meanwhile,
    /// and what the pass read of its states may be a late state of a writer taken over.
    #[error("reads it once its record holds still")]
    Reread,
}

impl From<extent_frame::Corrupt> for Error {
    fn from(corrupt: extent_frame::Corrupt) -> Self {
        Self::Corrupt(corrupt.0)
    }
}

impl From<extent_frame::Error> for Error {
    fn from(error: extent_frame::Error) -> Self {
        match error {
            extent_frame::Error::Corrupt(corrupt) => corrupt.into(),
            extent_frame::Error::Format(refused) => Self::BucketFormat(refused.found),
            extent_frame::Error::NoKey(key) => Self::NoKey(key),
        }
    }
}

macro_rules! rules {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        /// The rules doc-7's protocol relies on. The simulation turns each off by name,
        /// and the corresponding Stateright mutation in `crates/spec_models` removes it (doc-7, Testing).
        #[derive(Clone, Copy, Debug)]
        pub struct Rules {
            $($(#[$doc])* pub $name: bool,)*
        }

        impl Rules {
            pub const ALL: Self = Self { $($name: true,)* };

            /// Turn off a named rule for a simulation search or debugging run (board 14493).
            #[cfg(any(test, feature = "testing"))]
            pub fn turn_off(&mut self, name: &str) -> bool {
                match name {
                    $(stringify!($name) => self.$name = false,)*
                    _ => return false,
                }
                true
            }
        }
    };
}

rules! {
    /// A writer acknowledges what it uploaded only once a GET sent after it finds the cell's record
    /// its own taking still ([`states::count`]), and swaps the record only on that condition
    /// ([`head::swap`]): counted whatever is there, a writer taken over acknowledges commits its
    /// successor never sees (TASK-407, doc-33).
    /// Spec: `bucket/NoHeadSwap` (`crates/spec_models/src/bucket.rs`).
    head_swap,
    /// A segment's and a checkpoint's key names its writer's epoch ([`layout::segment`],
    /// [`layout::checkpoint`]): without it, two writers' segments of one number land at one key,
    /// the later over the earlier, which a head may name (TASK-407).
    /// Spec: `bucket/NoEpochKeys` (`crates/spec_models/src/bucket.rs`).
    epoch_keys,
    /// The collector keeps, of a live cell's objects its head does not name, those of the head's
    /// epoch it may yet name: segments and extents of their own at or past its end, checkpoints
    /// newer than its own; it deletes the rest, of epochs no swap of whose can succeed (TASK-407).
    /// Spec: `bucket/NoCollectorEpochs` (`crates/spec_models/src/bucket.rs`).
    collector_epochs,
    /// A writer mints extents from its epoch's range of sequence numbers, having checked, after
    /// recovering the cell, that the head is still its taking.
    /// Spec: `bucket/NoEpochSequences` (`crates/spec_models/src/bucket.rs`).
    epoch_sequences,
    /// The collector lists objects before it reads what cells need.
    /// Spec: `bucket/NoCandidatesFirst` (`crates/spec_models/src/bucket.rs`).
    candidates_first,
    /// A writer takes a cell's head only with a fencing token as high as the head's.
    /// Spec: `bucket/NoTokens` (`crates/spec_models/src/bucket.rs`).
    tokens,
    /// A cell is deleted only with a fencing token as high as its head's (TASK-45.1).
    /// Spec: `bucket/NoDeleteTokens` (`crates/spec_models/src/bucket.rs`).
    delete_tokens,
    /// A fork of a version reads its cell's head after it creates its own record: a version
    /// dropped before that fails it, its pass of the collector not having seen the child.
    /// Spec: `bucket/NoForksCheckVersions` (`crates/spec_models/src/bucket.rs`).
    forks_check_versions,
    /// A fork of a version's record says it is being made until that read found the version named,
    /// so that what never was made holds up no pass of the collector, whatever it names.
    /// Spec: `bucket/NoForksPending` (`crates/spec_models/src/bucket.rs`).
    forks_pending,
    /// The collector gives up on the forks being made of versions dropped.
    /// Spec: `bucket/NoCollectorAbandons` (`crates/spec_models/src/bucket.rs`).
    collector_abandons,
    /// A host's write-ahead log is put after the cell's end only if the cell's last commit is
    /// one of the log's or the one it started from: otherwise another writer's commits came after
    /// what the log holds, and it diverged (doc-14, Opening a cell).
    /// Spec: `bucket/NoWalFollows` (`crates/spec_models/src/bucket.rs`).
    wal_follows,
    /// cladefs: a fork of a cell to a child in another cell, a writable fork or a version's clone,
    /// has a reference under the parent's cell ([`layout::reference`]), for which that cell's
    /// passes keep the parent's state at the origin: a pass lists nothing of the child's cell, and,
    /// the parent deleted, would delete what the child inherits (TASK-395.3). Spec:
    /// `bucket/NoReferences` (`crates/spec_models/src/bucket.rs`).
    references,
    /// A version's clone writes its reference before it reads its cell's head (and after its own
    /// record, [`Rules::clones_record_first`]), whatever its cell, its origin's own too
    /// ([`lifecycle::fork_version`]): one that read the version named then wrote it before the
    /// version's drop, which a pass reading the version dropped read after.
    /// Spec: `bucket/NoForksReferFirst` (`crates/spec_models/src/bucket.rs`).
    clones_refer_first,
    /// A reference is retired, by a pass over its child's cell, only once that cell holds no live
    /// cell and no reference of its own: the child's forks inherit what it inherited, kept by its
    /// reference (TASK-395.4).
    /// Spec: `bucket/NoReferencesHeld` (`crates/spec_models/src/bucket.rs`).
    references_held,
    /// A pass lists its cell's references after it read the states, as it lists the records
    /// again, not with its candidates: listed then, it misses a clone's of a version a checkpoint
    /// of the version's cell dropped since (TASK-395.4).
    /// Spec: `bucket/NoReferencesRelisted` (`crates/spec_models/src/bucket.rs`).
    references_relisted,
    /// A pass keeps, of the parent's state at a referenced origin, what recovering it reads,
    /// not only the objects holding its extents: a child with no checkpoint of its own recovers
    /// through it (TASK-395.4).
    /// Spec: `bucket/NoForkPointsKept` (`crates/spec_models/src/bucket.rs`).
    origins_kept,
    /// A version's clone creates its record, saying it is being made, before its reference
    /// ([`lifecycle::fork_version`]): a reference then always has a record naming its origin, by
    /// which its child's cell's pass retires it, the clone's host dying or not; and a clone refused
    /// by a record there writes none. The other way round, a host dying between the two leaves a
    /// reference no record names, which no pass retires (TASK-395.10). Spec:
    /// `bucket/NoForksRecordFirst` (`crates/spec_models/src/bucket.rs`).
    clones_record_first,
    /// A reference retired, or taken back, is marked first ([`layout::retired`]), the mark kept for
    /// good under the parent's cell, and a pass over that cell deletes the references it lists
    /// marked: a writer whose read of the child's record came before, finding none, writes it
    /// after, which no record names and no recorder looks at again (TASK-395.13), or which the
    /// child's cell's passes, skipping that cell, dead and unchanged, never retire again
    /// (TASK-395.14). Its write changes the parent's cell's listing, whose next pass finds it.
    /// Spec: `bucket/NoRetirementsMarked` (`crates/spec_models/src/bucket.rs`).
    retirements_marked,
    /// cladefs: a pass keeps, for each version a live cell's head names, the cell's whole state
    /// at it and what recovering it reads, as for an origin (doc-18, TASK-476). Without it, as a
    /// test shows it needed, a checkpoint since covers the version's segments, which the pass
    /// deletes, and the version recovers not.
    /// Spec: `bucket/NoVersionsKept` (`crates/spec_models/src/bucket.rs`).
    versions_kept,
    /// cladefs: a takeover's swap of a cell's head names the versions it named
    /// ([`head::take_from`]), as it names its segments. Without it, as a test shows it needed, they
    /// are gone though no writer dropped them.
    /// Spec: `bucket/NoVersionsCarried` (`crates/spec_models/src/bucket.rs`).
    versions_carried,
    /// cladefs: a writer's state names a version only with the segment cutting it, as its
    /// acknowledgement names that segment ([`writer::Writer::acknowledge`]). Without it, as a test
    /// shows it needed, an acknowledgement names every version taken, those of segments it doesn't
    /// name among them, at a segment the state does not hold.
    /// Spec: `bucket/NoVersionsAcked` (`crates/spec_models/src/bucket.rs`).
    versions_acked,
    /// cladefs: the segments an acknowledgement names are fixed before its GET of the record is
    /// sent ([`writer::Writer::acknowledge`], doc-33): without it, a segment landing between the
    /// GET and its answer, after a take froze the cell, is told uploaded, and lost.
    /// Spec: `bucket/NoPrefixBeforeGet` (`crates/spec_models/src/bucket.rs`).
    prefix_before_get,
    /// cladefs: a reader acting on a cell's states (a fork authorising a child, a pass deleting)
    /// does so only with no take mid-way, the record's epoch the newest state's
    /// ([`layout::Head::trusted`], [`states::trusted`], doc-33): without it, a late state of the
    /// epoch taken over (a share never counted) is acted on, newer than what its taker carries.
    /// Spec: `bucket/NoStatesTrusted` (`crates/spec_models/src/bucket.rs`).
    states_trusted,
    /// cladefs: a trusted read reads the record again after the states, and starts again if it
    /// changed ([`states::trusted`], doc-33): without it, a take landing between the record and the
    /// states, then a late state of the epoch taken over, is read as the cell's.
    /// Spec: `bucket/NoCollectorReread` (`crates/spec_models/src/bucket.rs`).
    collector_reread,
    /// cladefs: a trusted read's second read of the record is sent once the listing that placed
    /// the newest state returned, beside that state's read ([`states::trusted`], doc-33, board
    /// 16633): without it, the record read again before the listing, a take landing between the
    /// two, then a late state of the epoch taken over, is read as the cell's.
    /// Spec: `bucket/NoRereadAfterListing` (`crates/spec_models/src/bucket.rs`).
    reread_after_listing,
    /// cladefs: a take's walk of the epoch it goes on from stops at its first segment missing
    /// ([`states::freeze`], doc-33): a segment past a gap was never acknowledged, its GET needing
    /// the gap's segment returned first. Without it, the take counts what lies past the gap.
    /// Spec: `bucket/NoContiguousPrefix` (`crates/spec_models/src/bucket.rs`).
    contiguous_prefix,
    /// cladefs: a state names the versions dropped whose cutting segments its `end` does not cover
    /// ([`layout::EpochState::dropped`], doc-33): without it, a taker counting those segments past
    /// `end` brings a version dropped, and told so, back from their footers.
    /// Spec: `bucket/NoDroppedNamed` (`crates/spec_models/src/bucket.rs`).
    dropped_named,
    /// cladefs: a trusted reader takes a live cell's progress to its newest state's end, never
    /// through segments landed past it ([`states::trusted`], doc-33): one landed there, not
    /// acknowledged, relocating an extent, would otherwise make a pass delete what the writer's
    /// state still reads.
    /// Spec: `bucket/NoCollectorToStateEnd` (`crates/spec_models/src/bucket.rs`).
    collector_to_state_end,
    /// cladefs: a cell made off the bucket path uploads nothing before its record is made
    /// (doc-33, Cells made off the bucket path; board 16305): without it, a host lost before the
    /// record leaves objects no record names, which a pass deletes from under a later maker.
    /// Nothing makes a cell off the bucket path yet: board 16305's local makes read it.
    /// Spec: `bucket/NoRecordBeforeUpload` (`crates/spec_models/src/bucket.rs`).
    record_before_upload,
    /// cladefs: nothing of a cell's is cleaned up while a take of it is mid-way, the record's epoch
    /// past the newest state's (doc-33, `statesTrusted` for cold GC): a superseded taker's state,
    /// landed, may be the newest then, naming extents it copied, which the live take never adopts.
    /// The collector's pass, which `states_trusted` stops whole mid-take, keeps the cell's extents
    /// of their own by this rule alone where that one is off.
    trusted_cleanup,
    /// cladefs: `head::take` keeps `<C>head.wal_peer` until the commits its peer holds are recovered
    /// from it and acknowledged in cold storage.
    /// Spec: `peer-wal/NoPreservePeerOnTake` (`crates/spec_models/src/peer_wal.rs`).
    wal_preserve_on_take,
    /// cladefs (board 17310): pre-upload coalescing never uploads a segment with punched dead runs
    /// (`local-punch`) without covering its freeing commit `punched_through_commit`.
    wal_coalesce_covers_punched,
    /// cladefs (board 18874): inline writer cleanup decides only from a state that has been both
    /// written and counted by a `states::count` GET of the taking record.
    /// Spec: `bucket/NoWriterCounts` (`crates/spec_models/src/bucket.rs`).
    writer_counts,
    /// cladefs (board 18874): inline writer cleanup lists `<C>refs/` after the state it decides by
    /// is written and counted, never before.
    /// Spec: `bucket/NoWriterListsAfter` (`crates/spec_models/src/bucket.rs`).
    writer_lists_after,
    /// cladefs (board 18874): inline writer cleanup keeps what recovering the head and each kept
    /// origin reads (`touched`), not only the objects holding their extents (`named`).
    /// Spec: `bucket/NoWriterKeepsRecovery` (`crates/spec_models/src/bucket.rs`).
    writer_keeps_recovery,
}

/// The rules the protocol keeps: all of them (cladefs: public, as `local_cell` keeps one too).
#[cfg(not(any(test, feature = "testing", all(falsim_cov, target_os = "linux"))))]
pub fn rules() -> Rules {
    Rules::ALL
}

/// Under `--config=falsim*` on Linux (never in production builds), allows paired negative-rule
/// mutant proofs (`docs/madsim-parity.md`) to disable a single named safety rule in a guest daemon
/// via `CLADEFS_FALSIM_DISABLE_RULE` while keeping the driver oracle intact.
#[cfg(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))]
pub fn rules() -> Rules {
    // The process's environment, read once: Falsim runs each host as processes of its own.
    static FALSIM_RULES: std::sync::LazyLock<Rules> = std::sync::LazyLock::new(|| {
        let Some(raw) = std::env::var_os("CLADEFS_FALSIM_DISABLE_RULE") else {
            return Rules::ALL;
        };
        let rule = raw.to_string_lossy();
        match rule.as_ref() {
            "" => Rules::ALL,
            "wal_follows" => {
                log::warn!("FALSIM MUTANT: disabled protocol rule wal_follows");
                Rules { wal_follows: false, ..Rules::ALL }
            }
            "wal_preserve_on_take" => {
                log::warn!("FALSIM MUTANT: disabled protocol rule wal_preserve_on_take");
                Rules { wal_preserve_on_take: false, ..Rules::ALL }
            }
            other => panic!("unknown CLADEFS_FALSIM_DISABLE_RULE={other:?}"),
        }
    });
    *FALSIM_RULES
}

#[cfg(any(test, feature = "testing"))]
thread_local! {
    static RULES: std::cell::Cell<Rules> = const { std::cell::Cell::new(Rules::ALL) };
}

/// The rules this thread's protocol keeps: all of them, but in tests that turn some off
/// ([`set_rules`]).
#[cfg(any(test, feature = "testing"))]
pub fn rules() -> Rules {
    RULES.with(|rules| rules.get())
}

/// Has this thread's protocol keep `rules` alone, as tests that see a rule needed do: bucket_cell's
/// own, and local_cell's simulation of the protocol (the `testing` feature).
#[cfg(any(test, feature = "testing"))]
pub fn set_rules(rules: Rules) {
    RULES.with(|cell| cell.set(rules));
}
