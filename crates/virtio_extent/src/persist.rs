// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The device in a snapshot of its VM (TASK-39.1), serialized as a version-prefixed tuple
//! `(version, state)` ([`FORMAT`]), beside its transport's state and [`VIRTIO_EXTENT_VERSION`],
//! which a restore checks ([`check_version`]).
//!
//! Because a VMM's snapshot format (Firecracker's `bitcode`) is not self-describing, [`State`]
//! serializes in serde as the 2-tuple `(FORMAT.current, fields)`, so that `bitcode` keeps full
//! columnar packing of the fields while [`Deserialize`] reads the leading `u32` version and calls
//! [`FORMAT`]'s check before decoding any of them, refusing another version by name rather than
//! failing with a raw bitcode schema error.
//!
//! The protocol (doc-4, Snapshots): the guest's filesystem is frozen, nothing open on the device
//! (`VIRTIO_EXTENT_T_FREEZE`), and the VM paused, its requests in flight served; the device forks
//! its cell then, to the version the snapshot holds of it, and records the window's mappings
//! ([`Device::take_snapshot`](crate::Device::take_snapshot)). A VM restored from the snapshot opens
//! a cell of its own, forked from that version if it doesn't exist (each restore its own, given
//! its path as it loads), and maps the window as it was, where it was in guest memory
//! ([`Device::restore`](crate::Device::restore)); its guest learns its cell ID as its
//! filesystem thaws.
//!
//! [`VIRTIO_EXTENT_VERSION`]: crate::protocol::VIRTIO_EXTENT_VERSION
//! [`check_version`]: crate::protocol::check_version

use bincode::Options as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::{CacheType, Config};

/// The family of an extent-store device's saved state in a VM snapshot, frozen (doc-28).
pub const FORMAT: formats::Format = formats::Format::new("snapshot extent state", 3, 3);

/// Maximum encoded device state accepted from a snapshot (64 MiB): bounds allocations from hostile
/// or corrupted snapshot bytes before bincode allocates `Vec<MappingState>` (AGENTS.md, Trust
/// boundaries).
pub const MAX_STATE_BYTES: u64 = 64 << 20;

/// What a snapshot of its VM holds of an extent-store device, besides its transport's state and
/// its protocol version. Serializes as a version-prefixed byte payload ([`State::encode`],
/// [`State::decode`]): its derived impls are of the fields alone, which its own put behind the
/// version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, formats::TypeFingerprint)]
#[serde(remote = "Self")]
pub struct State {
    /// Its configuration: its cell's path is the one a restore opens, unless the snapshot's
    /// load overrides it.
    pub config: ConfigState,
    /// Where the window was in guest memory, if the device has one.
    pub window_addr: Option<u64>,
    /// What the snapshot holds of its cell: a version, which a restore forks on any host, or
    /// version 0 of a cell moved whole. An ephemeral cell only in a state an older build wrote,
    /// which is read and not restored ([`EphemeralCell`]).
    pub target: cladefs::CellSnapshot,
    /// The window's mappings.
    pub mappings: Vec<MappingState>,
    /// Whether the guest's filesystem was frozen: it is, as a snapshot is taken.
    pub frozen: bool,
}

/// A device's configuration ([`Config`]), as a snapshot holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, formats::TypeFingerprint)]
pub struct ConfigState {
    pub id: String,
    pub tag: String,
    pub path_on_host: String,
    pub capacity: u64,
    pub dax_window_size: Option<u64>,
    /// cladefs: the most bytes of private pages the window holds, as configured (doc-13, TASK-502,
    /// board 10058).
    pub dax_private_max_bytes: Option<u64>,
    pub cladefsd_socket: String,
    /// cladefs: what it does with the guest's asks for uploaded commits (TASK-363).
    pub cache_type: CacheType,
    /// cladefs: where its guest's data requests go over vsock (board 14663): never in a snapshot,
    /// so none decoded; a restore gives its own, as its vsock
    /// device's path is its own (its load's override, `cladefs_overrides`). A snapshot of a guest
    /// that sent them so, restored without one, refuses its driver's features.
    #[serde(skip)]
    pub stream: Option<crate::config::StreamConfig>,
    /// cladefs: whether the window is the cell's block device (`VIRTIO_EXTENT_F_DISK`): never in
    /// the encoded state (Firecracker restores it from `virtio_state.avail_features`, libmachine
    /// from its own snapshot header).
    #[serde(skip)]
    pub disk: bool,
}

impl From<&Config> for ConfigState {
    fn from(config: &Config) -> Self {
        Self {
            id: config.id.clone(),
            tag: config.tag.clone(),
            path_on_host: config.path_on_host.clone(),
            capacity: config.capacity,
            dax_window_size: config.dax_window_size,
            dax_private_max_bytes: config.dax_private_max_bytes,
            cladefsd_socket: config.cladefsd_socket.clone(),
            cache_type: config.cache_type,
            stream: config.stream.clone(),
            disk: config.disk,
        }
    }
}

impl From<&ConfigState> for Config {
    fn from(config: &ConfigState) -> Self {
        Self {
            id: config.id.clone(),
            tag: config.tag.clone(),
            path_on_host: config.path_on_host.clone(),
            capacity: config.capacity,
            dax_window_size: config.dax_window_size,
            dax_private_max_bytes: config.dax_private_max_bytes,
            cladefsd_socket: config.cladefsd_socket.clone(),
            cache_type: config.cache_type,
            stream: config.stream.clone(),
            disk: config.disk,
        }
    }
}

/// A mapping of the window ([`cladefs::WindowMapping`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, formats::TypeFingerprint)]
pub struct MappingState {
    pub window_offset: u64,
    pub len: u64,
    pub contents: MappingContentsState,
}

/// What a mapping of the window maps ([`cladefs::MappingContents`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, formats::TypeFingerprint)]
pub enum MappingContentsState {
    Extent { cell: u64, sequence: u64, offset: u64 },
    Zeros,
}

impl From<&cladefs::WindowMapping> for MappingState {
    fn from(mapping: &cladefs::WindowMapping) -> Self {
        Self {
            window_offset: mapping.window_offset,
            len: mapping.len,
            contents: match mapping.contents {
                cladefs::MappingContents::Extent { extent, offset } => {
                    MappingContentsState::Extent {
                        cell: extent.cell,
                        sequence: extent.sequence,
                        offset,
                    }
                }
                cladefs::MappingContents::Zeros => MappingContentsState::Zeros,
            },
        }
    }
}

impl From<&MappingState> for cladefs::WindowMapping {
    fn from(mapping: &MappingState) -> Self {
        Self {
            window_offset: mapping.window_offset,
            len: mapping.len,
            contents: match mapping.contents {
                MappingContentsState::Extent { cell, sequence, offset } => {
                    cladefs::MappingContents::Extent {
                        extent: cladefs::ExtentId { cell, sequence },
                        offset,
                    }
                }
                MappingContentsState::Zeros => cladefs::MappingContents::Zeros,
            },
        }
    }
}

/// Errors decoding a versioned extent device [`State`].
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("snapshot extent state: truncated before version")]
    Truncated,
    #[error("snapshot extent state: {len} bytes exceeds maximum {max}")]
    TooLarge { len: usize, max: u64 },
    #[error("{0}")]
    Version(#[from] formats::Refused),
    #[error("snapshot extent state: {0}")]
    Decode(#[from] bincode::Error),
}

fn bincode_options() -> impl bincode::Options {
    bincode::DefaultOptions::new().with_fixint_encoding().reject_trailing_bytes()
}

impl State {
    /// Encodes this device state as `[version: u32 LE][bincode(fields)]`.
    /// Unbounded on encode so valid large DAX mapping tables never panic (hotbed review 90 finding
    /// 323, hotbed review 89 finding 326).
    pub fn encode(&self) -> Vec<u8> {
        bincode_options().serialize(self).expect("snapshot extent state serializes")
    }

    /// Like [`encode`](Self::encode), but preflights the exact serialized length and refuses to
    /// allocate or serialize if it would exceed `max_bytes` (review 370 #2194).
    pub fn encode_bounded(&self, max_bytes: u64) -> Result<Vec<u8>, DecodeError> {
        let len = bincode_options().serialized_size(self).expect("snapshot extent state size");
        if len > max_bytes {
            return Err(DecodeError::TooLarge {
                len: usize::try_from(len).unwrap_or(usize::MAX),
                max: max_bytes,
            });
        }
        let mut buf = Vec::with_capacity(len as usize);
        bincode_options().serialize_into(&mut buf, self).expect("snapshot extent state serializes");
        Ok(buf)
    }

    /// Decodes a version-prefixed device state, bounding the input size and checking [`FORMAT`]
    /// before decoding its payload and refusing trailing bytes.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(DecodeError::TooLarge { len: bytes.len(), max: MAX_STATE_BYTES });
        }
        let (version, payload) = bytes.split_first_chunk::<4>().ok_or(DecodeError::Truncated)?;
        FORMAT.check(u32::from_le_bytes(*version))?;
        let Fields(state) =
            bincode_options().with_limit(payload.len() as u64).deserialize(payload)?;
        Ok(state)
    }
}

/// [`State`]'s fields, as its derived impls serialize them, behind no version.
struct Fields<T>(T);

impl Serialize for Fields<&State> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        State::serialize(self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for Fields<State> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        State::deserialize(deserializer).map(Self)
    }
}

impl Serialize for State {
    /// Serializes as `(FORMAT.current, fields)` so that `bitcode` keeps columnar field packing and
    /// never blows Firecracker's 10 MB `Snapshot::load` limit (hotbed review 90 finding 324).
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeTuple as _;
        let mut tuple = serializer.serialize_tuple(2)?;
        tuple.serialize_element(&FORMAT.current)?;
        tuple.serialize_element(&Fields(self))?;
        tuple.end()
    }
}

impl<'de> Deserialize<'de> for State {
    /// Deserializes `(version, fields)`, checking `version` against [`FORMAT`] before asking the
    /// deserializer to read the fields.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = State;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a versioned snapshot extent device state (version, state)")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let version: u32 = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::custom(DecodeError::Truncated))?;
                FORMAT.check(version).map_err(serde::de::Error::custom)?;
                let Fields(state) = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                Ok(state)
            }
        }

        deserializer.deserialize_tuple(2, Visitor)
    }
}

/// What a snapshot of the device holds of its cell (TASK-39.1): the version of its cell it was
/// taken at, forked on restore, or version 0 of a cell moved whole ([`SnapshotMode::Migration`]),
/// opened as it is; and the window's mappings then, which the restored VM's window maps again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub version: cladefs::CellVersion,
    pub mappings: Vec<cladefs::WindowMapping>,
}

/// A saved state names an ephemeral cell, which older builds wrote of a VM suspended on its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "the snapshot is of a VM with an ephemeral cell, {0}, which ended with that VM: {errno} (only \
     a snapshot whose cells are all persistent is restored)",
    errno = cladefs::Errno::ENOTSUP
)]
pub struct EphemeralCell(pub cladefs::CellId);

impl TryFrom<&State> for Snapshot {
    type Error = EphemeralCell;

    fn try_from(state: &State) -> Result<Self, EphemeralCell> {
        let version = match state.target {
            cladefs::CellSnapshot::Version(version) => version,
            cladefs::CellSnapshot::LocalEphemeral { tenant, cell, .. } => {
                return Err(EphemeralCell(cladefs::CellId { tenant, id: cell }));
            }
        };
        let mappings = state.mappings.iter().map(cladefs::WindowMapping::from).collect();
        Ok(Self { version, mappings })
    }
}

/// How a snapshot of an extent-store device is taken ([`Device::take_snapshot_with`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotMode {
    /// Normal forkable VM snapshot: requires the guest's filesystem to be frozen
    /// (`VIRTIO_EXTENT_T_FREEZE`), checks that no private DAX pages remain, and makes a new cell
    /// version that restores fork from. Refused of a VM with any ephemeral cell
    /// ([`SnapshotError::EphemeralCell`]), which has no versions and ends with its VM.
    #[default]
    Versioned,
    /// Live-migration snapshot: skips the guest frozen check and makes no cell version
    /// (`version.version == 0`, keeping `version.cell` for restore verification), recording the
    /// DAX window's mappings for a cell moved whole via `HandOverCell`. Still refuses if private
    /// DAX pages or uncommitted open extents exist, which would be lost when releasing the cell.
    Migration,
}

/// Errors taking a snapshot of a device (TASK-39.1).
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error(
        "Extent device {0}: its guest's filesystem is not frozen (fsfreeze it before the \
         snapshot, and thaw it after)"
    )]
    NotFrozen(String),
    #[error(
        "Extent device {0}: its VM has an ephemeral cell, a disk's or its memory's, which ends with \
         the VM, so no snapshot can hold it: move the VM to another host (`for_migration`), or give \
         it persistent cells alone to suspend it"
    )]
    EphemeralCell(String),
    #[error("Extent device {0}: its cell is currently released (reopen it first)")]
    Released(String),
    #[error(
        "Extent device {0}: its cell has uncommitted open extents (sync or freeze the guest's \
         filesystem before taking a migration snapshot)"
    )]
    NotQuiescent(String),
    #[error("Extent device {0}: cannot make a version of its cell: {1}")]
    Version(String, cladefs::Errno),
    #[error("Extent device {0}: cannot list its DAX window's mappings: {1}")]
    Mappings(String, cladefs::Errno),
    #[error(
        "Extent device {0}: its DAX window holds {1} private pages, whose bytes no extent holds \
         (freeze the guest's filesystem, which rebinds them)"
    )]
    Private(String, u64),
    #[error(
        "Extent device {0}: its DAX window is a pmem device's memory, of a memory backend's VM, \
         whose cells aren't migrated"
    )]
    PmemWindow(String),
    #[error(
        "Extent device {0} is a disk, whose window is its cell's image: no snapshot keeps it yet \
         (board 14870)"
    )]
    Disk(String),
}

#[cfg(test)]
mod tests {
    use formats::TypeFingerprint;

    use super::*;

    fn sample_state() -> State {
        State {
            config: ConfigState {
                id: "extents".into(),
                tag: "fxfs".into(),
                path_on_host: "/store".into(),
                capacity: 1 << 30,
                dax_window_size: Some(64 << 20),
                dax_private_max_bytes: Some(1 << 20),
                cladefsd_socket: "/cladefsd.sock".into(),
                cache_type: CacheType::Unsafe,
                stream: None,
                disk: false,
            },
            window_addr: Some(1 << 40),
            target: cladefs::CellSnapshot::Version(cladefs::CellVersion {
                tenant: 2,
                cell: 77,
                version: 5,
            }),
            mappings: vec![
                MappingState {
                    window_offset: 4096,
                    len: 8192,
                    contents: MappingContentsState::Extent { cell: 3, sequence: 9, offset: 0 },
                },
                MappingState {
                    window_offset: 1 << 21,
                    len: 4096,
                    contents: MappingContentsState::Zeros,
                },
            ],
            frozen: true,
        }
    }

    fn minimal_state() -> State {
        State {
            config: ConfigState {
                id: "root".into(),
                tag: "data".into(),
                path_on_host: "/var/lib/cladefs/cell".into(),
                capacity: 16 << 20,
                dax_window_size: None,
                dax_private_max_bytes: None,
                cladefsd_socket: "/run/cladefsd.sock".into(),
                cache_type: CacheType::Writeback,
                stream: None,
                disk: false,
            },
            window_addr: None,
            target: cladefs::CellSnapshot::Version(cladefs::CellVersion {
                tenant: 0,
                cell: 1,
                version: 0,
            }),
            mappings: Vec::new(),
            frozen: false,
        }
    }

    /// As builds wrote it that suspended a VM with an ephemeral cell.
    fn ephemeral_state() -> State {
        State {
            target: cladefs::CellSnapshot::LocalEphemeral { tenant: 2, cell: 88, committed: 42 },
            ..sample_state()
        }
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<SnapshotState>(env!("CARGO_MANIFEST_DIR"));
    }

    struct SnapshotState;

    impl formats::golden::Family for SnapshotState {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            vec![
                ("state", sample_state().encode()),
                ("state-minimal", minimal_state().encode()),
                ("state-ephemeral", ephemeral_state().encode()),
            ]
        }

        /// The state's fields as JSON, which leaves out those never in a snapshot.
        fn written(version: u32, _: &str, bytes: &[u8]) -> Result<String, String> {
            if version != 3 {
                return Err(format!("no decoder of version {version}"));
            }
            let state = State::decode(bytes).map_err(|err| err.to_string())?;
            serde_json::to_string_pretty(&Fields(&state)).map_err(|err| err.to_string())
        }

        fn read(_: &str, bytes: &[u8]) -> Result<(), String> {
            State::decode(bytes).map(drop).map_err(|err| err.to_string())
        }

        fn fingerprint(version: u32) -> Option<String> {
            assert_eq!(version, 3, "no types of version {version}");
            Some(format!("{}\n", State::fingerprint()))
        }
    }

    /// A snapshot that an older build took of a VM with an ephemeral cell is read, and refused to
    /// whoever restores it, saying why.
    #[test]
    fn an_ephemeral_cells_state_is_read_and_not_restored() {
        let mut refused = Vec::new();
        for (case, bytes) in formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 3) {
            let state = State::decode(&bytes).unwrap();
            if let Err(err) = Snapshot::try_from(&state) {
                refused.push((case, err));
            }
        }
        let cell = cladefs::CellId { tenant: 2, id: 88 };
        assert_eq!(refused, [("state-ephemeral".to_owned(), EphemeralCell(cell))]);
        let said = EphemeralCell(cell).to_string();
        assert!(said.contains(&cell.to_string()), "{said}");
        assert!(said.contains(&cladefs::Errno::ENOTSUP.to_string()), "{said}");
    }

    #[test]
    fn other_versions_and_malformed_bytes_are_refused() {
        // Truncated before version.
        for short in [&[][..], &[3], &[3, 0, 0]] {
            assert!(matches!(State::decode(short), Err(DecodeError::Truncated)));
        }
        // Unsupported versions are refused by FORMAT.check before bincode runs, even when the
        // payload after the 4-byte version is arbitrary bytes of a future schema.
        for bad_version in [0u32, FORMAT.oldest - 1, FORMAT.current + 1, u32::MAX] {
            let mut bytes = bad_version.to_le_bytes().to_vec();
            bytes.extend_from_slice(b"future schema bytes");
            let err = State::decode(&bytes).unwrap_err();
            let named = format!("snapshot extent state version {bad_version}: this build reads ");
            assert!(err.to_string().starts_with(&named), "{err}");
        }
        // Trailing bytes after a valid payload are refused.
        let mut trailing = sample_state().encode();
        trailing.push(0);
        assert!(matches!(State::decode(&trailing), Err(DecodeError::Decode(_))));

        // Serde round-trip via bincode directly (both Version and LocalEphemeral), and unsupported
        // version refused by serde Deserialize before reading the fields.
        for state in [sample_state(), ephemeral_state()] {
            let encoded = bincode_options().serialize(&state).unwrap();
            assert_eq!(encoded, state.encode());
            let decoded: State = bincode_options().deserialize(&encoded).unwrap();
            assert_eq!(decoded, state);
        }
        let future = FORMAT.current + 1;
        let future_encoded = bincode_options().serialize(&(future, "incompatible future")).unwrap();
        let err = bincode_options().deserialize::<State>(&future_encoded).unwrap_err();
        let named = format!("snapshot extent state version {future}: this build reads ");
        assert!(err.to_string().contains(&named), "{err}");

        // Hotbed review 90 finding 323 & review 89 finding 326: encoding a valid state larger than
        // MAX_STATE_BYTES does not panic, while decode enforces MAX_STATE_BYTES explicitly.
        let mut huge = sample_state();
        huge.mappings = (0..1_550_000u64)
            .map(|i| MappingState {
                window_offset: i * 4096,
                len: 4096,
                contents: MappingContentsState::Extent { cell: 3, sequence: i, offset: 0 },
            })
            .collect();
        let huge_bytes = huge.encode();
        assert!(huge_bytes.len() as u64 > MAX_STATE_BYTES);
        assert!(matches!(
            State::decode(&huge_bytes),
            Err(DecodeError::TooLarge { len, max }) if len == huge_bytes.len() && max == MAX_STATE_BYTES
        ));
    }

    #[test]
    fn config_state_preserves_dax_private_max_bytes_directly() {
        let config = Config {
            id: "extents".into(),
            tag: "fxfs".into(),
            path_on_host: "/store".into(),
            capacity: 1 << 30,
            dax_window_size: Some(64 << 20),
            dax_private_max_bytes: Some(3 * 4096),
            cladefsd_socket: "/cladefsd.sock".into(),
            cache_type: CacheType::Writeback,
            stream: None,
            disk: false,
        };
        let state = ConfigState::from(&config);
        assert_eq!(state.dax_private_max_bytes, Some(3 * 4096));
        assert_eq!(Config::from(&state), config);
    }

    #[test]
    fn a_bounded_encoding_refuses_past_its_bound() {
        let state = sample_state();
        let encoded = state.encode();
        assert_eq!(state.encode_bounded(encoded.len() as u64).unwrap(), encoded);
        assert!(matches!(
            state.encode_bounded(encoded.len() as u64 - 1),
            Err(DecodeError::TooLarge { len, max })
                if len == encoded.len() && max == encoded.len() as u64 - 1
        ));
    }

    mod proptests {
        use proptest::prelude::*;

        use super::*;
        use crate::protocol::DAX_WINDOW_ALIGNMENT;

        fn edge_u64() -> BoxedStrategy<u64> {
            prop_oneof![
                Just(0u64),
                Just(1),
                Just(4096),
                Just(DAX_WINDOW_ALIGNMENT - 1),
                Just(DAX_WINDOW_ALIGNMENT),
                Just(DAX_WINDOW_ALIGNMENT + 1),
                Just(MAX_STATE_BYTES - 1),
                Just(MAX_STATE_BYTES),
                Just(MAX_STATE_BYTES + 1),
                Just(u64::MAX - 1),
                Just(u64::MAX),
                any::<u64>(),
            ]
            .boxed()
        }

        fn arb_mapping() -> BoxedStrategy<MappingState> {
            let contents = prop_oneof![
                (edge_u64(), edge_u64(), edge_u64()).prop_map(|(cell, sequence, offset)| {
                    MappingContentsState::Extent { cell, sequence, offset }
                }),
                Just(MappingContentsState::Zeros),
            ];
            (edge_u64(), edge_u64(), contents)
                .prop_map(|(window_offset, len, contents)| MappingState {
                    window_offset,
                    len,
                    contents,
                })
                .boxed()
        }

        fn arb_config_state() -> BoxedStrategy<ConfigState> {
            let text = "[a-zA-Z0-9_./@-]{0,40}";
            let cache_type = prop_oneof![Just(CacheType::Unsafe), Just(CacheType::Writeback)];
            let stream = prop::option::of(
                (any::<u32>(), text)
                    .prop_map(|(port, listener)| crate::config::StreamConfig { port, listener }),
            );
            (
                text,
                text,
                text,
                edge_u64(),
                prop::option::of(edge_u64()),
                prop::option::of(edge_u64()),
                text,
                cache_type,
                stream,
                any::<bool>(),
            )
                .prop_map(
                    |(
                        id,
                        tag,
                        path_on_host,
                        capacity,
                        dax_window_size,
                        dax_private_max_bytes,
                        cladefsd_socket,
                        cache_type,
                        stream,
                        disk,
                    )| ConfigState {
                        id,
                        tag,
                        path_on_host,
                        capacity,
                        dax_window_size,
                        dax_private_max_bytes,
                        cladefsd_socket,
                        cache_type,
                        stream,
                        disk,
                    },
                )
                .boxed()
        }

        fn arb_target() -> BoxedStrategy<cladefs::CellSnapshot> {
            prop_oneof![
                (edge_u64(), edge_u64(), edge_u64()).prop_map(|(tenant, cell, version)| {
                    cladefs::CellSnapshot::Version(cladefs::CellVersion { tenant, cell, version })
                }),
                (edge_u64(), edge_u64(), edge_u64()).prop_map(|(tenant, cell, committed)| {
                    cladefs::CellSnapshot::LocalEphemeral { tenant, cell, committed }
                }),
            ]
            .boxed()
        }

        fn arb_state() -> BoxedStrategy<State> {
            (
                arb_config_state(),
                prop::option::of(edge_u64()),
                arb_target(),
                prop::collection::vec(arb_mapping(), 0..24),
                any::<bool>(),
            )
                .prop_map(|(config, window_addr, target, mappings, frozen)| State {
                    config,
                    window_addr,
                    target,
                    mappings,
                    frozen,
                })
                .boxed()
        }

        /// Expected persisted form of `state`: `stream` and `disk` are not carried in the
        /// wire format and always decode as `None` and `false`.
        fn persisted_projection(mut state: State) -> State {
            state.config.stream = None;
            state.config.disk = false;
            state
        }

        proptest! {
            #[test]
            fn state_encode_decode_roundtrip_and_bounded_preflight(
                state in arb_state(),
                extra_bound in prop_oneof![Just(0u64), Just(1), Just(64), Just(MAX_STATE_BYTES)],
            ) {
                let encoded = state.encode();
                let expected = persisted_projection(state.clone());

                // Direct decode and serde bincode deserialize agree on every field.
                let decoded = State::decode(&encoded).expect("valid state decodes");
                prop_assert_eq!(&decoded, &expected);
                let serde_encoded = bincode_options().serialize(&state).expect("serde encode");
                prop_assert_eq!(&serde_encoded, &encoded);
                let serde_decoded: State =
                    bincode_options().deserialize(&encoded).expect("serde decode");
                prop_assert_eq!(&serde_decoded, &expected);

                // encode_bounded exact boundary: len succeeds, len - 1 fails with TooLarge.
                let len = encoded.len() as u64;
                prop_assert_eq!(&state.encode_bounded(len).unwrap(), &encoded);
                prop_assert_eq!(
                    &state.encode_bounded(len.saturating_add(extra_bound)).unwrap(),
                    &encoded
                );
                let too_large = matches!(
                    state.encode_bounded(len - 1),
                    Err(DecodeError::TooLarge { len: got, max })
                        if got == encoded.len() && max == len - 1
                );
                prop_assert!(too_large);
            }

            #[test]
            fn unknown_versions_truncations_trailing_bytes_and_bitflips(
                state in arb_state(),
                bad_version in prop_oneof![
                    Just(0u32),
                    Just(1),
                    Just(FORMAT.oldest - 1),
                    Just(FORMAT.current + 1),
                    Just(u32::MAX),
                    (FORMAT.current + 1)..=u32::MAX,
                ],
                raw_payload in prop::collection::vec(any::<u8>(), 0..64),
                trunc_ratio in 0.0f64..1.0,
                trailing in prop::collection::vec(any::<u8>(), 1..=16),
                flip_pos in any::<proptest::sample::Index>(),
                flip_bit in 0u8..8,
            ) {
                // Unsupported version is always refused by FORMAT.check before reading payload.
                let mut bad_ver_bytes = bad_version.to_le_bytes().to_vec();
                bad_ver_bytes.extend_from_slice(&raw_payload);
                prop_assert!(matches!(State::decode(&bad_ver_bytes), Err(DecodeError::Version(_))));

                let encoded = state.encode();

                // Any proper prefix is rejected: Truncated for < 4 bytes, Decode for >= 4 bytes.
                let cut = ((encoded.len() as f64) * trunc_ratio).floor() as usize;
                let cut = cut.min(encoded.len() - 1);
                let truncated = State::decode(&encoded[..cut]);
                if cut < 4 {
                    prop_assert!(matches!(truncated, Err(DecodeError::Truncated)));
                } else {
                    prop_assert!(matches!(truncated, Err(DecodeError::Decode(_))));
                }

                // Trailing bytes after a valid payload are always refused.
                let mut with_trailing = encoded.clone();
                with_trailing.extend_from_slice(&trailing);
                prop_assert!(matches!(State::decode(&with_trailing), Err(DecodeError::Decode(_))));

                // Single-bit flip anywhere in the encoded buffer must never panic; if a flipped
                // buffer happens to remain a valid state (e.g. a flipped integer/string bit), its
                // decode -> re-encode -> decode roundtrip must be exact.
                let mut flipped = encoded;
                let idx = flip_pos.index(flipped.len());
                flipped[idx] ^= 1u8 << flip_bit;
                if let Ok(decoded) = State::decode(&flipped) {
                    let reencoded = decoded.encode();
                    prop_assert_eq!(State::decode(&reencoded).unwrap(), decoded);
                }
            }
        }
    }

    #[test]
    fn decode_rejects_crafted_huge_string_length_prefix_without_allocating() {
        // Version + huge u64 String length for `config.id` inside a 12-byte buffer (board 19107).
        let mut bytes = FORMAT.current.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(1u64 << 50).to_le_bytes());
        assert!(matches!(State::decode(&bytes), Err(DecodeError::Decode(_))));
    }
}
