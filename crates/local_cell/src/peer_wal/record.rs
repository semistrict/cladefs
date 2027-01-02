// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a cell's writer sends its backup peer of its commits, and the peer keeps, as bytes it
//! can't read: of each segment the commits are made in, a log, a header ([`LogHeader`]) and a
//! record of each commit ([`LogRecord`]), its contents and the runs of extents' data it sealed in
//! the segment, encrypted as the segment's raw file holds them (`docs/design/peer-wal.md`).
//!
//! A host taking the cell over reads them, of a writer that may have been of another build: a
//! format of its own, frozen ([`FORMAT`]).

use crate::dir::File;
use crate::layout::SegmentId;
use crate::raw::RawEncryption;
use crate::untrusted::Cursor;
use anyhow::{Context as _, Error, anyhow, ensure};
use extent_frame::segment::Contents;
use extent_frame::{KeyId, Salt};
use extent_keys::{MAC_LEN, SALT_LEN};
use formats::TypeFingerprint;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The records' format, frozen (doc-28): each log's header says its version, and each record, as a
/// log may outlive the build that began it. The records were the cell directory's before, whose
/// versions this goes on from.
pub const FORMAT: formats::Format = formats::Format::new("peer WAL records", 22, 22);

/// The version that a bucket at `storage`, one this build writes, has its cells' records written at
/// (doc-28).
pub fn format_for_storage(storage: u32) -> Result<u32, formats::GateError> {
    // One arm for each storage version this build writes.
    const _: () = assert!(
        formats::gates::OLDEST_WRITABLE_STORAGE == 14 && formats::gates::CURRENT_STORAGE == 15,
        "the writable storage versions moved: which version of the records does each write?"
    );
    formats::gates::check_writable_storage(storage)?;
    Ok(FORMAT.current)
}

/// Where a log's records start, after its header.
pub(crate) const LOG_RECORDS: u64 = 4096;

/// A commit's record in its segment's log: its contents, and the runs its extents were sealed in.
/// cladefs: a record authentic and whole that doesn't decode as one is refused, never read in
/// another form (board 10062).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct LogRecord {
    pub contents: Contents,
    pub runs: Runs,
}

/// What a [`LogRecord`] holds of the runs its commit sealed, in the order its contents name them
/// (`Contents::runs`: cladefs: those of the commit it goes on with too, TASK-92.41).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) enum Runs {
    /// Nothing: of a log on its writer's own disk, which had them beside it. None is sent.
    Synced,
    /// The CRC32C of each, as [`Runs::Synced`].
    Checked(Vec<u32>),
    /// Their bytes, one after another.
    Held(Bytes),
}

/// cladefs: bytes, which bincode writes as a length and the bytes, not a sequence of each byte's
/// value, as it would a `Vec<u8>`: a record holding a commit's runs encodes as fast as it copies.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Bytes(pub Vec<u8>);

/// As bincode writes it: bytes, not a sequence.
impl TypeFingerprint for Bytes {
    fn fingerprint() -> String {
        "bytes".to_owned()
    }
}

impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Bytes;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<Bytes, E> {
                Ok(Bytes(bytes.to_vec()))
            }
            fn visit_byte_buf<E: serde::de::Error>(self, bytes: Vec<u8>) -> Result<Bytes, E> {
                Ok(Bytes(bytes))
            }
        }
        deserializer.deserialize_byte_buf(Visitor)
    }
}

impl Runs {
    /// Those that `contents` name, read back from `raw`, the raw file of their segment.
    pub fn held<F: File>(contents: &Contents, raw: &F) -> Result<Self, Error> {
        let mut bytes = Vec::new();
        for &(extent, offset, len) in contents.runs() {
            let start = bytes.len();
            bytes.resize(start + len as usize, 0);
            raw.read_at(&mut bytes[start..], offset)
                .with_context(|| format!("reading {extent:?}'s run back"))?;
        }
        Ok(Self::Held(Bytes(bytes)))
    }
}

impl LogRecord {
    /// The records of `bytes`, which are at `start` in `segment`'s log, salted with `salt`, that
    /// are whole, and how many of the bytes those are. Each is followed by its MAC, which is
    /// checked: one not authentic under `encryption`, the log's, fails it, naming it, as does one
    /// this build doesn't read.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn decode_from(
        bytes: &[u8],
        start: u64,
        salt: u64,
        segment: SegmentId,
        encryption: &RawEncryption,
    ) -> Result<(Vec<Self>, usize), Error> {
        let refused = std::cell::RefCell::new(None);
        let (records, end) = decode_with(bytes, salt, |at, payload| {
            let (payload, mac) = payload.split_at_checked(payload.len().checked_sub(MAC_LEN)?)?;
            let at = start.checked_add(at as u64)?;
            let mac = mac.try_into().expect("a MAC's bytes");
            if !encryption.verify(at, payload, mac) {
                refused.replace(Some((at, "is not authentic".to_owned())));
                return None;
            }
            // Hashed whole, and authentic: a record of another form or of a version this build
            // doesn't read, never read as one, nor taken for the log's torn end (board 10062,
            // doc-28).
            match read_versioned(payload) {
                Ok(record) => match record.contents.validate_sequences_and_totals() {
                    Ok(()) => Some(record),
                    Err(err) => {
                        refused.replace(Some((at, format!("has invalid contents: {err}"))));
                        None
                    }
                },
                Err(err) => {
                    refused.replace(Some((at, format!("is not a record this build reads: {err}"))));
                    None
                }
            }
        });
        match refused.into_inner() {
            Some((at, why)) => Err(anyhow::anyhow!("{segment:?}'s log: its record at {at} {why}")),
            None => Ok((records, end)),
        }
    }
}

/// What a log's header begins with, the version after it ([`FORMAT`]), then the salt of its
/// records, so that one of another log's, past a log's own, reads as none of it (TASK-301); then
/// the segment the log is of, the cell's ID then the number; cladefs: then the DEK its segment's
/// raw file is encrypted under and its log authenticated with, its cell's and its generation, and
/// the salt of their subkeys (`raw::RawEncryption`), then the header's MAC, then an 8-byte
/// rapidhash of the header fields and MAC, which tells a header torn to a reader with no key (board
/// 6902). Each record is followed by its MAC, of its offset in the log and its bytes (TASK-411.5),
/// and holds of the runs of its commit what the raw file stores, encrypted.
const LOG_KIND: &[u8; 4] = b"FXLG";

/// What a log of version `format` begins with.
const fn log_magic_for(format: u32) -> [u8; 8] {
    let version = format.to_le_bytes();
    [b'F', b'X', b'L', b'G', version[0], version[1], version[2], version[3]]
}

/// cladefs: the bytes of a log's header's first fields ([`LOG_KIND`]).
const LOG_FIELDS: usize = LOG_KIND.len() + 4 + 3 * 8;

/// cladefs: the bytes of the header's keyless integrity hash (board 6902).
const LOG_HASH: usize = 8;

/// cladefs: the bytes of a log's header that say anything ([`LOG_KIND`]).
const LOG_HEADER: usize = LOG_FIELDS + 8 + 4 + SALT_LEN + MAC_LEN + LOG_HASH;

/// cladefs: the bytes of a log's header its MAC is of: all before the MAC.
const LOG_SIGNED: usize = LOG_FIELDS + 8 + 4 + SALT_LEN;

/// cladefs: the bytes of a log's header its keyless integrity hash covers: all before the hash.
const LOG_HASHED: usize = LOG_HEADER - LOG_HASH;

/// cladefs: the header of `segment`'s log, its records salted with `salt`, MACed by `encryption`,
/// of version `format` (doc-28).
fn log_header_as(
    salt: u64,
    segment: SegmentId,
    encryption: &RawEncryption,
    format: u32,
) -> Vec<u8> {
    let mut header = vec![0; LOG_RECORDS as usize];
    let fields = [salt, segment.cell, segment.number].map(u64::to_le_bytes);
    header[..8].copy_from_slice(&log_magic_for(format));
    header[8..LOG_FIELDS].copy_from_slice(fields.as_flattened());
    let mut at = LOG_FIELDS;
    let key = (encryption.key.cell.to_le_bytes(), encryption.key.generation.to_le_bytes());
    for field in [&key.0[..], &key.1[..], &encryption.salt.0[..]] {
        header[at..at + field.len()].copy_from_slice(field);
        at += field.len();
    }
    let mac = encryption.mac(0, &header[..at]);
    header[at..at + MAC_LEN].copy_from_slice(&mac);
    at += MAC_LEN;
    let hash = rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
        &header[..at],
        &rapidhash::v1::DEFAULT_RAPID_SECRETS,
    );
    header[at..at + LOG_HASH].copy_from_slice(&hash.to_le_bytes());
    header
}

/// The header of `segment`'s log at [`FORMAT`]'s current version.
#[cfg(test)]
pub(crate) fn log_header(salt: u64, segment: SegmentId, encryption: &RawEncryption) -> Vec<u8> {
    log_header_as(salt, segment, encryption, FORMAT.current)
}

/// cladefs: a segment's log's header, as its bytes say ([`LogHeader::of`]): the salt of its
/// records, and the DEK and salt of its encryption, with the bytes its MAC is of, and the MAC.
pub(crate) struct LogHeader {
    pub salt: u64,
    encrypted: (KeyId, Salt, [u8; MAC_LEN]),
    signed: Vec<u8>,
}

impl LogHeader {
    /// The header of `log`, `segment`'s log's bytes, if it has one, and it is `segment`'s: bytes
    /// of the peer's, untrusted, read through [`Cursor`] (board 5436).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn of(log: &[u8], segment: SegmentId) -> Option<Self> {
        let (header, _) = log.split_first_chunk::<LOG_HEADER>()?;
        let mut fields = Cursor::new(header);
        if fields.array()? != *LOG_KIND || FORMAT.check(fields.u32()?).is_err() {
            return None;
        }
        let (salt, cell, number) = (fields.u64()?, fields.u64()?, fields.u64()?);
        if (SegmentId { cell, number }) != segment {
            return None;
        }
        let key = KeyId { cell: fields.u64()?, generation: fields.u32()? };
        let key_salt = Salt(fields.array()?);
        let mac = fields.array()?;
        let hash = fields.u64()?;
        let (hashed, _) = header.split_first_chunk::<LOG_HASHED>()?;
        if rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
            hashed,
            &rapidhash::v1::DEFAULT_RAPID_SECRETS,
        ) != hash
        {
            return None;
        }
        let (signed, _) = header.split_first_chunk::<LOG_SIGNED>()?;
        Some(Self { salt, encrypted: (key, key_salt, mac), signed: signed.to_vec() })
    }

    /// The encryption of `segment`'s raw file and log, as this, its log's header, says, under the
    /// DEK of `keys`' it names, the header's MAC checked: refused if `keys` hold no such DEK, or
    /// its MAC is not the header's.
    pub fn encryption(
        &self,
        segment: SegmentId,
        keys: &bucket_cell::keys::Ring,
    ) -> Result<Arc<RawEncryption>, Error> {
        let (key, salt, mac) = &self.encrypted;
        let keys = keys.of(segment.cell);
        let dek = extent_frame::Keys::dek(&keys, *key).ok_or_else(|| {
            anyhow::anyhow!(
                "{segment:?}'s raw file is encrypted under {key:?}, which the cell holds not"
            )
        })?;
        let encryption = RawEncryption::of(dek, *key, *salt);
        ensure!(
            encryption.verify(0, &self.signed, mac),
            "{segment:?}'s log: its header is not authentic"
        );
        Ok(Arc::new(encryption))
    }
}

/// cladefs: a salt for the records of a log of `segment`'s begun in `lifetime`, a value of the
/// opening of the cell that began it (`Segments::open`): none another log had, as a cell whose
/// segments all left numbers its next from 0 again, its epoch past theirs.
pub(crate) fn new_salt(lifetime: u64, segment: SegmentId) -> u64 {
    let mut bytes = [0; 24];
    bytes[..8].copy_from_slice(&lifetime.to_le_bytes());
    bytes[8..16].copy_from_slice(&segment.cell.to_le_bytes());
    bytes[16..].copy_from_slice(&segment.number.to_le_bytes());
    rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
        &bytes,
        &rapidhash::v1::DEFAULT_RAPID_SECRETS,
    ) | 1
}

/// The log of a segment as its writer sends it: where its next record goes, which are made one at a
/// time, in their commits' order.
pub(crate) struct SegmentLog {
    end: u64,
    salt: u64,
    /// cladefs: what MACs its records (TASK-411.5).
    encryption: Arc<RawEncryption>,
    /// The version of its header and records (doc-28).
    format: u32,
}

impl SegmentLog {
    /// A segment's log, of no records yet, salted with `salt`, MACed by `encryption`, of version
    /// `format`.
    pub fn new(salt: u64, encryption: Arc<RawEncryption>, format: u32) -> Self {
        Self { end: LOG_RECORDS, salt, encryption, format }
    }

    /// `record`, as `segment`'s log holds it after those before; and first, before its first
    /// record, the log's header, of [`LOG_RECORDS`] bytes, or nothing.
    pub fn append(&mut self, segment: SegmentId, record: &LogRecord) -> (Vec<u8>, Vec<u8>) {
        let header = match self.end == LOG_RECORDS {
            true => log_header_as(self.salt, segment, &self.encryption, self.format),
            false => Vec::new(),
        };
        let framed = framed_as(record, self.end, self.salt, &self.encryption, self.format);
        self.end += framed.len() as u64;
        (header, framed)
    }
}

/// `record` as a log holds it at `at`: of version `format`, MACed at `at` by `encryption`
/// (TASK-411.5), and framed, salted with `salt`.
fn framed_as(
    record: &LogRecord,
    at: u64,
    salt: u64,
    encryption: &RawEncryption,
    format: u32,
) -> Vec<u8> {
    let mut payload = versioned_as(record, format);
    let mac = encryption.mac(at, &payload);
    payload.extend_from_slice(&mac);
    frame_salted(&payload, salt)
}

/// `record` framed at [`FORMAT`]'s current version.
#[cfg(test)]
pub(crate) fn framed(
    record: &LogRecord,
    at: u64,
    salt: u64,
    encryption: &RawEncryption,
) -> Vec<u8> {
    framed_as(record, at, salt, encryption, FORMAT.current)
}

/// A record's header: its payload's length, and its hash.
const HEADER: usize = 4 + 8;

/// The seed of records' hashes.
const SEED: u64 = 0x6678_6461_7832_0001;

fn hash(payload: &[u8]) -> u64 {
    // Frozen format hash (doc-28): keep rapidhash v1 (including 1.x's 48-byte `V1_BUG = true`
    // behavior and default C++ secrets) so existing on-disk cell records stay readable.
    let secrets = rapidhash::v1::RapidSecrets::seed_cpp(SEED ^ payload.len() as u64);
    rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(payload, &secrets)
}

/// cladefs: `record`'s bytes: the version they are of (`format`), then its bincode (doc-28): what
/// [`read_versioned`] reads.
fn versioned_as(record: &LogRecord, format: u32) -> Vec<u8> {
    let mut bytes = format.to_le_bytes().to_vec();
    bincode::serialize_into(&mut bytes, record).expect("records serialize");
    bytes
}

/// cladefs: the record `bytes` hold, as [`versioned_as`] wrote it: refused if its version is one this
/// build doesn't read, or if it doesn't decode, as that version's, whole, with no bytes past it.
/// What says the version is read first, whatever follows, so that a record of another version is
/// named, never taken for one torn.
fn read_versioned(bytes: &[u8]) -> Result<LogRecord, Error> {
    use bincode::Options as _;
    let (version, record) = bytes.split_first_chunk::<4>().ok_or_else(|| anyhow!("no version"))?;
    FORMAT.check(u32::from_le_bytes(*version))?;
    let options = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(record.len() as u64)
        .reject_trailing_bytes();
    Ok(options.deserialize(record)?)
}

/// cladefs: `payload`, a record's, as a log holds it, its hash salted with `salt`: its header, then
/// it.
fn frame_salted(payload: &[u8], salt: u64) -> Vec<u8> {
    let len = u32::try_from(payload.len()).expect("a record is under 4 GiB");
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.extend_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(&(hash(payload) ^ salt).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

/// cladefs: the records at the start of `bytes` that are whole and intact, their hashes salted with
/// `salt` ([`frame_salted`]), each payload's as `parse` reads it, given where in `bytes` its
/// record starts, and how many bytes they take.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_with<R>(
    bytes: &[u8],
    salt: u64,
    parse: impl Fn(usize, &[u8]) -> Option<R>,
) -> (Vec<R>, usize) {
    let mut records = Vec::new();
    let mut at = 0usize;
    while let Some(header_end) = at.checked_add(HEADER)
        && let Some(header) = bytes.get(at..header_end)
    {
        let Some((len_bytes, rest)) = header.split_first_chunk::<4>() else { break };
        let Some((expected_bytes, _)) = rest.split_first_chunk::<8>() else { break };
        let len = u32::from_le_bytes(*len_bytes) as usize;
        let expected = u64::from_le_bytes(*expected_bytes);
        let Some(payload_end) = header_end.checked_add(len) else { break };
        let Some(payload) = bytes.get(header_end..payload_end) else { break };
        if len == 0 || hash(payload) ^ salt != expected {
            break;
        }
        let Some(record) = parse(at, payload) else { break };
        records.push(record);
        at = payload_end;
    }
    (records, at)
}

/// The golden corpus (doc-28): segment 3's log of cell `0x2f/7`, salted `0x5a1d`, under the tests'
/// DEK of the cell, a raw-file salt of `0x33`s, of a record that checks its runs, then one that
/// holds them.
#[cfg(test)]
mod golden {
    use super::*;

    const SEGMENT: SegmentId = SegmentId { cell: 7, number: 3 };

    fn encryption() -> RawEncryption {
        let (dek, key) = bucket_cell::testing::encrypting(bucket_cell::layout::test_cell(7));
        RawEncryption::of(dek, key, Salt([0x33; SALT_LEN]))
    }

    fn log() -> Vec<u8> {
        let encryption = encryption();
        let mut log = log_header(0x5a1d, SEGMENT, &encryption);
        let contents = |epoch: u64, extent: u64| Contents {
            commits: vec![epoch << 20 | 2],
            extents: vec![(extent_device::ExtentId::new(7, extent), 0, 4096)],
            next_sequence: extent + 1,
            ..Contents::default()
        };
        let records = [
            LogRecord { contents: contents(1, 1), runs: Runs::Checked(vec![0xc0ffee]) },
            LogRecord { contents: contents(2, 2), runs: Runs::Held(Bytes(vec![0xab; 16])) },
        ];
        for record in &records {
            let end = log.len() as u64;
            log.extend(framed(record, end, 0x5a1d, &encryption));
        }
        log
    }

    /// `bytes`, the corpus's log, as this build reads it: its salt and records, as their `{:#?}`.
    fn log_said(bytes: &[u8]) -> Result<String, Error> {
        let salt = LogHeader::of(bytes, SEGMENT).ok_or_else(|| anyhow!("no header"))?.salt;
        let rest = bytes.get(LOG_RECORDS as usize..).context("a header cut short")?;
        let (records, whole) =
            LogRecord::decode_from(rest, LOG_RECORDS, salt, SEGMENT, &encryption())?;
        ensure!(whole == rest.len(), "{} bytes past its records", rest.len() - whole);
        Ok(format!("salt {salt:#x}\n{records:#?}"))
    }

    struct Records;

    impl formats::golden::Family for Records {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            vec![("log", log())]
        }

        fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
            match version {
                22 => said(case, bytes),
                _ => Err(format!("no decoder of version {version}")),
            }
        }

        fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
            said(case, bytes).map(drop)
        }

        fn fingerprint(version: u32) -> Option<String> {
            assert_eq!(version, 22, "no types of version {version}");
            Some(<LogRecord as TypeFingerprint>::fingerprint() + "\n")
        }
    }

    fn said(case: &str, bytes: &[u8]) -> Result<String, String> {
        match case {
            "log" => log_said(bytes).map_err(|err| format!("{err:#}")),
            _ => Err(format!("no file {case}")),
        }
    }

    /// A length past the record's bytes is refused before anything is allocated for it (board 19107).
    #[test]
    fn a_length_past_the_record_is_refused() {
        let mut bytes = FORMAT.current.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(1u64 << 50).to_le_bytes());
        assert!(read_versioned(&bytes).is_err());
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<Records>(env!("CARGO_MANIFEST_DIR"));
    }
}
