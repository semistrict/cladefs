// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a bucket's metadata ([`layout::METADATA`], `metadata.json`, board 17383): the storage
//! version its hosts write (doc-28), which [`crate::gates`] reads and ratchets, and every storage
//! version whose objects it may hold, as JSON.
//!
//! A field is added to it with no version of anything bumped: its readers keep what they don't
//! know ([`Metadata::unknown`]), and write it back as they found it when they change what they
//! do. So that this build's golden cases stay what it writes, a field added later is optional and
//! left out while it has no value (`#[serde(default, skip_serializing_if = ...)]`), with a case of
//! its own. [`FORMAT`]'s version rises only for a change no older reader may read past.

use crate::layout;
use formats::gates::{CURRENT_STORAGE, OLDEST_STORAGE};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The frozen family of a bucket's metadata.
pub const FORMAT: formats::Format = formats::Format::new("bucket metadata", 1, 1);

/// The most a bucket's metadata is read of (64 KiB): untrusted bytes, never decoded past it.
pub const MAX_BYTES: usize = 64 << 10;

/// The storage version of a bucket that never recorded one: a build from before `metadata.json`
/// formatted it. No build's own, and below every one's.
pub const UNRECORDED: u32 = 0;

/// A bucket's metadata, as `metadata.json` holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    /// [`FORMAT`]'s version.
    pub format: u32,
    /// The storage version its hosts write ([`formats::gates`]).
    pub storage: u32,
    /// Every storage version whose objects it may hold: each one it was at, recorded as it was
    /// ratcheted to it, so never one fewer than it holds. Only added to.
    pub storage_versions: BTreeSet<u32>,
    /// The fields of builds newer than this one, which it keeps as it found them.
    #[serde(flatten)]
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

/// What every version of a bucket's metadata says: which it is.
#[derive(Deserialize)]
struct Versioned {
    format: u32,
}

impl Metadata {
    /// That of a bucket at `storage`, holding objects of no other version.
    pub fn at(storage: u32) -> Self {
        Self {
            format: FORMAT.current,
            storage,
            storage_versions: BTreeSet::from([storage]),
            unknown: serde_json::Map::new(),
        }
    }

    /// It, ratcheted to `storage`, whose objects it may hold from then on.
    pub fn moved_to(&self, storage: u32) -> Self {
        let mut moved = self.clone();
        moved.storage = storage;
        moved.storage_versions.insert(storage);
        moved
    }

    /// It as `metadata.json` holds it: JSON, indented, as an operator reads it in the bucket.
    /// Refused past [`MAX_BYTES`], which no host could read back.
    pub fn encode(&self) -> Result<Vec<u8>, Refusal> {
        let mut bytes = serde_json::to_vec_pretty(self)
            // Numbers, a set of them, and values decoded from JSON: nothing that fails to encode.
            .expect("a bucket's metadata encodes");
        bytes.push(b'\n');
        if bytes.len() > MAX_BYTES {
            return Err(Refusal::TooLarge(bytes.len()));
        }
        Ok(bytes)
    }

    /// Decodes `bytes`, untrusted, refusing what means nothing: a format this build doesn't read,
    /// or a storage version it is at that it says it holds no objects of. Whether this build reads
    /// or writes that version is another question ([`formats::gates::check_writable_storage`]).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, Refusal> {
        if bytes.len() > MAX_BYTES {
            return Err(Refusal::TooLarge(bytes.len()));
        }
        let corrupt = |err: serde_json::Error| Refusal::Corrupt(err.to_string());
        // By itself first: another version's other fields may be any, and its refusal names it.
        let Versioned { format } = serde_json::from_slice(bytes).map_err(corrupt)?;
        FORMAT.check(format)?;
        let metadata: Self = serde_json::from_slice(bytes).map_err(corrupt)?;
        if !metadata.storage_versions.contains(&metadata.storage) {
            return Err(Refusal::Corrupt(format!(
                "at storage version {}, which it holds no objects of",
                metadata.storage
            )));
        }
        Ok(metadata)
    }

    /// The storage versions it may hold objects of that this build doesn't read.
    pub fn unread(&self) -> impl Iterator<Item = u32> {
        let read = OLDEST_STORAGE..=CURRENT_STORAGE;
        self.storage_versions.iter().copied().filter(move |version| !read.contains(version))
    }

    /// Warns of what its bucket may hold that this build doesn't read ([`Metadata::unread`]): a
    /// warning alone, as each such object is refused by name where it is met, and the rest of the
    /// bucket is as good as any other's (the user, 2026-12-22, hotbed question 742).
    pub(crate) fn warn_of_unread(&self) {
        let unread: Vec<String> = (self.unread())
            .map(|version| match version {
                UNRECORDED => "never recorded".to_owned(),
                version => version.to_string(),
            })
            .collect();
        if !unread.is_empty() {
            log::warn!(
                "cladefs: the bucket may hold objects of storage versions {}: this build reads \
                 {OLDEST_STORAGE} to {CURRENT_STORAGE}, and refuses each of the others where it \
                 meets one",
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

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;

    struct BucketMetadata;

    impl formats::golden::Family for BucketMetadata {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            // Fixed numbers, whatever this build's storage version: the cases never change.
            let formatted = Metadata::at(13);
            vec![
                ("formatted", formatted.encode().unwrap()),
                ("ratcheted", formatted.moved_to(14).encode().unwrap()),
            ]
        }

        fn written(version: u32, _case: &str, bytes: &[u8]) -> Result<String, String> {
            assert_eq!(version, 1);
            Metadata::decode(bytes)
                .map(|metadata| format!("{metadata:#?}"))
                .map_err(|e| e.to_string())
        }

        fn read(_case: &str, bytes: &[u8]) -> Result<(), String> {
            Metadata::decode(bytes).map(drop).map_err(|err| err.to_string())
        }

        // None: its readers keep fields they don't know, which a fingerprint of its types would
        // refuse to see added.
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<BucketMetadata>(env!("CARGO_MANIFEST_DIR"));
    }

    /// What a newer build adds is read past and kept: decoded, moved and encoded again, it is
    /// there as it was. So is what an older one kept there, as its retired `fxfs`.
    #[test]
    fn fields_it_does_not_know_are_kept() {
        let newer = br#"{
            "format": 1,
            "storage": 1,
            "fxfs": 66,
            "storage_versions": [1],
            "scanned": {"through": 1, "at": "2027-01-01"},
            "zones": ["a", "b"]
        }"#;
        let metadata = Metadata::decode(newer).unwrap();
        assert_eq!(metadata.storage, 1);
        let moved = metadata.moved_to(CURRENT_STORAGE).encode().unwrap();
        let moved = Metadata::decode(&moved).unwrap();
        assert_eq!(moved.unknown, metadata.unknown);
        assert_eq!(moved.unknown.len(), 3);
        assert_eq!(moved.storage_versions, BTreeSet::from([1, CURRENT_STORAGE]));
    }

    /// What a build reads alone is unread by it: every version but those of its range.
    #[test]
    fn versions_out_of_the_builds_range_are_unread() {
        for storage in formats::adversarial::boundary_u32s(CURRENT_STORAGE) {
            // Read as it says: whether this build writes it is its ratchet's to refuse.
            let metadata = Metadata::decode(&Metadata::at(storage).encode().unwrap()).unwrap();
            assert_eq!(metadata.storage, storage);
            let read = (OLDEST_STORAGE..=CURRENT_STORAGE).contains(&storage);
            assert_eq!(metadata.unread().next(), (!read).then_some(storage));
        }
    }

    #[test]
    fn what_means_nothing_is_refused() {
        let json = |format: &str, storage: &str, versions: &str| {
            format!(r#"{{"format":{format},"storage":{storage},"storage_versions":{versions}}}"#)
        };
        let newer = (FORMAT.current + 1).to_string();
        for bad in [
            String::new(),
            "not json".to_owned(),
            "[]".to_owned(),
            r#"{"storage":1,"storage_versions":[1]}"#.to_owned(),
            r#"{"format":1,"storage_versions":[1]}"#.to_owned(),
            r#"{"format":1,"storage":1}"#.to_owned(),
            json("0", "1", "[1]"),
            json(&newer, "1", "[1]"),
            json("4294967296", "1", "[1]"),
            json("1", "-1", "[1]"),
            json("1", "1.5", "[1]"),
            json("1", "4294967296", "[1]"),
            json("1", "1", "[]"),
            json("1", "2", "[1]"),
            json("1", "1", r#"["1"]"#),
            json("1", "1", "[1, -1]"),
        ] {
            assert!(Metadata::decode(bad.as_bytes()).is_err(), "should refuse {bad:?}");
        }
        // Another version's is refused by that version's name, whatever else it holds.
        let named = format!("bucket metadata version {newer}");
        for newer in [json(&newer, "1", "[1]"), format!(r#"{{"format":{newer},"at":[]}}"#)] {
            let unread = Metadata::decode(newer.as_bytes()).unwrap_err();
            assert!(unread.to_string().contains(&named), "{unread}");
        }
        let oversized = vec![b' '; MAX_BYTES + 1];
        assert_eq!(Metadata::decode(&oversized), Err(Refusal::TooLarge(MAX_BYTES + 1)));
        formats::adversarial::assert_decoder_survives(
            "bucket metadata",
            &Metadata::at(OLDEST_STORAGE).moved_to(CURRENT_STORAGE).encode().unwrap(),
            Metadata::decode,
        );
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        const KNOWN_KEYS: [&str; 3] = ["format", "storage", "storage_versions"];

        fn edge_u32() -> impl Strategy<Value = u32> {
            prop_oneof![
                1 => Just(UNRECORDED),
                1 => Just(1u32),
                1 => Just(OLDEST_STORAGE),
                1 => Just(CURRENT_STORAGE),
                1 => Just(u32::MAX - 1),
                1 => Just(u32::MAX),
                4 => any::<u32>(),
            ]
        }

        fn json_string() -> impl Strategy<Value = String> {
            prop_oneof![
                1 => Just(String::new()),
                2 => prop_oneof![
                    Just("quote\"and\\slash".to_owned()),
                    Just("line\nbreak\r\ttab".to_owned()),
                    Just("ctrl\u{0000}\u{001f}".to_owned()),
                    Just("unicode-é-日本語-🎉".to_owned()),
                    Just("format_extra".to_owned()),
                    Just("_storage".to_owned()),
                ],
                3 => "[a-zA-Z0-9_./:-]{0,24}",
                2 => proptest::collection::vec(any::<char>(), 0..=16)
                    .prop_map(|cs| cs.into_iter().collect()),
            ]
        }

        fn json_value() -> impl Strategy<Value = serde_json::Value> {
            let leaf = prop_oneof![
                1 => Just(serde_json::Value::Null),
                2 => any::<bool>().prop_map(serde_json::Value::Bool),
                2 => prop_oneof![
                    1 => Just(i64::MIN),
                    1 => Just(-1i64),
                    1 => Just(0i64),
                    1 => Just(1i64),
                    1 => Just(i64::MAX),
                    3 => any::<i64>(),
                ]
                .prop_map(|n| serde_json::Value::Number(n.into())),
                2 => prop_oneof![
                    1 => Just(0u64),
                    1 => Just(1u64),
                    1 => Just(u64::MAX),
                    3 => any::<u64>(),
                ]
                .prop_map(|n| serde_json::Value::Number(n.into())),
                3 => json_string().prop_map(serde_json::Value::String),
            ];
            leaf.prop_recursive(3, 32, 4, |inner| {
                prop_oneof![
                    proptest::collection::vec(inner.clone(), 0..=4)
                        .prop_map(serde_json::Value::Array),
                    proptest::collection::btree_map(json_string(), inner, 0..=4)
                        .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
                ]
            })
        }

        fn unknown_map() -> impl Strategy<Value = serde_json::Map<String, serde_json::Value>> {
            let key = json_string().prop_map(|k| {
                if KNOWN_KEYS.contains(&k.as_str()) { format!("unknown_{k}") } else { k }
            });
            proptest::collection::btree_map(key, json_value(), 0..=8)
                .prop_map(|m| m.into_iter().collect())
        }

        proptest! {
            /// Arbitrary nested unknown JSON fields survive `encode -> decode -> mutate known
            /// fields -> encode -> decode` verbatim while known field mutations take effect.
            #[test]
            fn unknown_fields_survive_decode_mutate_reencode(
                storage in edge_u32(),
                extra_versions in proptest::collection::btree_set(edge_u32(), 0..=8),
                new_storage in edge_u32(),
                unknown in unknown_map(),
            ) {
                let mut storage_versions = extra_versions;
                storage_versions.insert(storage);
                let meta = Metadata {
                    format: FORMAT.current,
                    storage,
                    storage_versions: storage_versions.clone(),
                    unknown: unknown.clone(),
                };
                let encoded = meta.encode().unwrap();

                let decoded = Metadata::decode(&encoded).unwrap();
                prop_assert_eq!(&decoded, &meta);

                let moved = decoded.moved_to(new_storage);
                let roundtripped = Metadata::decode(&moved.encode().unwrap()).unwrap();
                prop_assert_eq!(&roundtripped.unknown, &unknown);
                prop_assert_eq!(roundtripped.storage, new_storage);
                prop_assert_eq!(roundtripped.format, FORMAT.current);
                let mut expected_versions = storage_versions;
                expected_versions.insert(new_storage);
                prop_assert_eq!(roundtripped.storage_versions, expected_versions);
            }

            /// Metadata of a format this build doesn't read, or at a storage version it holds no
            /// objects of, is refused whatever unknown fields are beside.
            #[test]
            fn invalid_metadata_refused_with_unknown_fields(
                storage in edge_u32(),
                bad_format in prop_oneof![Just(0u32), FORMAT.current + 1..=u32::MAX],
                misplaced in any::<bool>(),
                unknown in unknown_map(),
            ) {
                let (format, held) =
                    if misplaced { (FORMAT.current, storage ^ 1) } else { (bad_format, storage) };
                let mut object = unknown;
                object.insert("format".to_owned(), serde_json::json!(format));
                object.insert("storage".to_owned(), serde_json::json!(storage));
                object.insert("storage_versions".to_owned(), serde_json::json!([held]));
                let bytes = serde_json::to_vec(&serde_json::Value::Object(object)).unwrap();
                prop_assert!(Metadata::decode(&bytes).is_err());
            }
        }
    }
}
