// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: host incarnation identity for ephemeral cells (`CLADEFSD_EPHEMERAL`), plus the frozen
//! `ephemeral host` format family codec (doc-28, `formats/ephemeral-host/`).
//!
//! As of storage v11 (`bucket layout` v43), ephemeral cell ownership, promotion, and live
//! migration are fenced entirely in the bucket via `<C>head` (`Record::ephemeral_owner` /
//! `Record::promoting` / `Record::transfer`). The local directory only persists the host's
//! `incarnation` ID.
//!
//! Version 3 (ungated at `storage` v13): `Entry` and `Migrating` accept unknown JSON fields from
//! newer builds and preserve them across rewrites and copies; version 2 stays readable and
//! continues rejecting unknown fields.

use crate::CellId;
use anyhow::{Context as _, Error, bail};
use bucket_cell::layout::Origin;
use host_fs::aio;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The host's ephemeral identity directory holding its persisted `incarnation` number.
pub struct Host {
    incarnation: u64,
}

/// Per-host state holding the opened ephemeral identity directory (board 10962) and a lazy
/// fallback incarnation for standalone ephemeral cells on hosts without `CLADEFSD_EPHEMERAL`.
pub struct State {
    host: Mutex<Option<Arc<Host>>>,
    standalone: AtomicU64,
}

impl State {
    pub fn new() -> Self {
        Self { host: Mutex::new(None), standalone: AtomicU64::new(0) }
    }
}

/// The frozen family of ephemeral host files (doc-28, board 10048), whose first line is [`HEADER`]
/// and the version:
/// - 2: names in padded base 32, refuses unknown JSON fields on `Entry` and `Migrating`.
/// - 3 (ungated at `storage` v13): `Entry` and `Migrating` accept and preserve unknown JSON fields.
pub const FORMAT: formats::Format = formats::Format::new("ephemeral host", 2, 3);

/// Returns the ephemeral host format version to write for a bucket gated at `storage` (doc-28),
/// refusing any level outside `OLDEST_WRITABLE_STORAGE..=CURRENT_STORAGE`.
pub fn format_for_storage(storage: u32) -> Result<u32, formats::gates::GateError> {
    const _: () = assert!(
        formats::gates::OLDEST_WRITABLE_STORAGE == bucket_cell::layout::STORAGE_PEER_WAL
            && formats::gates::CURRENT_STORAGE == bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
        "storage ratchet floor/current moved: update ephemeral_host::format_for_storage"
    );
    formats::gates::check_writable_storage(storage)?;
    if storage >= bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS {
        Ok(FORMAT.current)
    } else {
        Ok(2)
    }
}

/// What each file's first line says before its version.
const HEADER: &str = "cladefs ephemeral host ";

/// Known JSON field names on [`Entry`].
const ENTRY_KNOWN_FIELDS: [&str; 6] = ["child", "origin", "path", "bucket", "epoch", "migrating"];
/// Known JSON field names on [`Migrating::Receiving`].
const RECEIVING_KNOWN_FIELDS: [&str; 2] = ["id", "token"];
/// Known JSON field names on [`Migrating::HandedOver`].
const HANDED_OVER_KNOWN_FIELDS: [&str; 2] = ["id", "peer"];

/// The error of a file whose first line names no version of [`FORMAT`]: refused (a version named,
/// but not read, is [`formats::Refused`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a file of no ephemeral host format, its first line {found:?}: refused")]
pub struct Format {
    /// Its first line, its first 64 characters.
    pub found: String,
}

/// Frozen format 2 schema (doc-28, `formats/ephemeral-host/2/`): `#[serde(deny_unknown_fields)]`
/// preserved for decoding v2 records and encoding on buckets gated at `OLDEST_WRITABLE_STORAGE`.
mod v2 {
    use super::{CellId, Origin, PathBuf};
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Entry {
        pub(super) child: CellId,
        pub(super) origin: Origin,
        pub(super) path: PathBuf,
        pub(super) bucket: String,
        pub(super) epoch: u64,
        pub(super) migrating: Option<Migrating>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) enum Migrating {
        Receiving { id: u64, token: u64 },
        HandedOver { id: u64, peer: String },
    }

    impl From<Migrating> for super::Migrating {
        fn from(m: Migrating) -> Self {
            match m {
                Migrating::Receiving { id, token } => {
                    Self::Receiving { id, token, unknown: serde_json::Map::new() }
                }
                Migrating::HandedOver { id, peer } => {
                    Self::HandedOver { id, peer, unknown: serde_json::Map::new() }
                }
            }
        }
    }

    impl From<Entry> for super::Entry {
        fn from(e: Entry) -> Self {
            Self {
                child: e.child,
                origin: e.origin,
                path: e.path,
                bucket: e.bucket,
                epoch: e.epoch,
                migrating: e.migrating.map(Into::into),
                unknown: serde_json::Map::new(),
            }
        }
    }
}

/// Legacy journal entry schema (`formats/ephemeral-host/2..=3/`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub child: CellId,
    pub origin: Origin,
    pub path: PathBuf,
    pub bucket: String,
    pub epoch: u64,
    pub migrating: Option<Migrating>,
    /// Fields added by newer builds, preserved verbatim across v3 rewrites and copies.
    #[serde(flatten, default)]
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

/// Legacy migration state schema (`formats/ephemeral-host/2..=3/`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Migrating {
    Receiving {
        id: u64,
        token: u64,
        /// Fields added by newer builds, preserved verbatim across v3 rewrites and copies.
        #[serde(flatten, default)]
        unknown: serde_json::Map<String, serde_json::Value>,
    },
    HandedOver {
        id: u64,
        peer: String,
        /// Fields added by newer builds, preserved verbatim across v3 rewrites and copies.
        #[serde(flatten, default)]
        unknown: serde_json::Map<String, serde_json::Value>,
    },
}

impl Migrating {
    fn has_unknown(&self) -> bool {
        match self {
            Self::Receiving { unknown, .. } | Self::HandedOver { unknown, .. } => {
                !unknown.is_empty()
            }
        }
    }

    fn validate(&self) -> Result<(), Error> {
        let (known, unknown, variant): (&[&str], _, &str) = match self {
            Self::Receiving { unknown, .. } => (&RECEIVING_KNOWN_FIELDS, unknown, "Receiving"),
            Self::HandedOver { unknown, .. } => (&HANDED_OVER_KNOWN_FIELDS, unknown, "HandedOver"),
        };
        for key in unknown.keys() {
            if known.contains(&key.as_str()) {
                bail!(
                    "ephemeral host Migrating::{variant} unknown collides with known field {key:?}"
                );
            }
        }
        Ok(())
    }
}

impl Entry {
    /// Rejects unknown maps that collide with known field names on `self` or `self.migrating`.
    pub fn validate(&self) -> Result<(), Error> {
        for key in self.unknown.keys() {
            if ENTRY_KNOWN_FIELDS.contains(&key.as_str()) {
                bail!("ephemeral host Entry unknown collides with known field {key:?}");
            }
        }
        if let Some(m) = &self.migrating {
            m.validate()?;
        }
        Ok(())
    }

    fn has_unknown(&self) -> bool {
        !self.unknown.is_empty() || self.migrating.as_ref().is_some_and(Migrating::has_unknown)
    }
}

/// Opens the host's ephemeral identity directory at `dir` on `host_ctx`, persisting a new odd
/// non-zero incarnation if not yet present.
pub async fn open_on(host_ctx: &crate::Host, dir: &Path) -> Result<Arc<Host>, Error> {
    aio::create_dir_all_durably(dir).await.with_context(|| format!("making {}", dir.display()))?;
    let path = dir.join(INCARNATION);
    let incarnation = match read_bounded(&path, MAX_FIXED_RECORD_BYTES).await? {
        Some(incarnation) => incarnation,
        None => {
            let incarnation = node_local::sim_random_u64().unwrap_or_else(rand::random) | 1;
            let storage = host_ctx.bucket_host().ratchet().storage();
            write_durably(&path, &encode_for_storage(&incarnation, storage)?).await?;
            incarnation
        }
    };
    let mut root_dir = aio::read_dir(dir).await?;
    while let Some(found) = root_dir.next_entry().await? {
        let entry_path = found.path();
        if is_staged_incarnation(&entry_path)
            && let Err(err) = aio::remove_file(&entry_path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err.into());
        }
    }
    let host = Arc::new(Host { incarnation });
    *host_ctx.ephemeral.host.lock().unwrap() = Some(host.clone());
    log::info!("{}", opened(dir, incarnation));
    Ok(host)
}

/// Opens the host's ephemeral identity directory on the process-default host context.
#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub async fn open(dir: &Path) -> Result<Arc<Host>, Error> {
    open_on(crate::Host::process(), dir).await
}

/// What the daemon logs as it opens the host's ephemeral directory at `dir` of `incarnation`.
pub fn opened(dir: &Path, incarnation: u64) -> String {
    format!("cladefsd: ephemeral cells at {}, incarnation {}", dir.display(), said(incarnation))
}

/// An incarnation printed in base 32 (board 8521, hotbed question 480).
pub fn said(incarnation: u64) -> base32_id::Short {
    base32_id::Short(incarnation)
}

/// `host_ctx`'s opened ephemeral identity, or `ENOTSUP` if `CLADEFSD_EPHEMERAL` is not configured.
pub fn host_on(host_ctx: &crate::Host) -> Result<Arc<Host>, crate::Errno> {
    host_ctx.ephemeral.host.lock().unwrap().clone().ok_or(crate::Errno::ENOTSUP)
}

/// Returns a guaranteed non-zero odd incarnation for `host_ctx`: the persisted incarnation if
/// [`open_on`] was called, or a lazily generated per-`Host` incarnation for standalone ephemeral
/// cells running without an explicit `CLADEFSD_EPHEMERAL` directory.
pub fn incarnation_on(host_ctx: &crate::Host) -> u64 {
    if let Ok(host) = host_on(host_ctx) {
        return host.incarnation();
    }
    let existing = host_ctx.ephemeral.standalone.load(Ordering::Acquire);
    if existing != 0 {
        return existing;
    }
    let fresh = node_local::sim_random_u64().unwrap_or_else(rand::random) | 1;
    match host_ctx.ephemeral.standalone.compare_exchange(
        0,
        fresh,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => fresh,
        Err(other) => other,
    }
}

impl Host {
    /// Its incarnation, which its ephemeral cells' heads name.
    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }
}

const INCARNATION: &str = "incarnation";
/// Maximum encoded size accepted for a fixed ephemeral host record (64 KiB).
pub const MAX_FIXED_RECORD_BYTES: u64 = 64 << 10;
const MAX_HEADER_LINE_BYTES: u64 = 128;

fn check_encoded_size(len: usize, max_bytes: u64) -> Result<(), Error> {
    if len as u64 > max_bytes {
        bail!("encoded ephemeral host record of {len} bytes exceeds {max_bytes} byte limit");
    }
    Ok(())
}

/// Encodes `value` with the [`FORMAT`] header line for `storage` followed by JSON, enforcing
/// [`MAX_FIXED_RECORD_BYTES`].
pub fn encode_for_storage(value: &impl Serialize, storage: u32) -> Result<Vec<u8>, Error> {
    let version = format_for_storage(storage)?;
    let mut bytes = format!("{HEADER}{version}\n").into_bytes();
    serde_json::to_writer(&mut bytes, value)?;
    check_encoded_size(bytes.len(), MAX_FIXED_RECORD_BYTES)?;
    Ok(bytes)
}

/// Encodes an [`Entry`] for a bucket gated at `storage`: writes v3 at `CURRENT_STORAGE`, or
/// frozen v2 at `OLDEST_WRITABLE_STORAGE` (refusing non-empty `unknown` with `FormatGated`).
pub fn encode_entry_for_storage(entry: &Entry, storage: u32) -> Result<Vec<u8>, Error> {
    entry.validate()?;
    let version = format_for_storage(storage)?;
    let mut bytes = format!("{HEADER}{version}\n").into_bytes();
    if version >= 3 {
        serde_json::to_writer(&mut bytes, entry)?;
    } else {
        if entry.has_unknown() {
            return Err(bucket_cell::Error::FormatGated {
                family: "storage",
                needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
                gated: storage,
            }
            .into());
        }
        let legacy = v2::Entry {
            child: entry.child,
            origin: entry.origin,
            path: entry.path.clone(),
            bucket: entry.bucket.clone(),
            epoch: entry.epoch,
            migrating: entry.migrating.as_ref().map(|m| match m {
                Migrating::Receiving { id, token, .. } => {
                    v2::Migrating::Receiving { id: *id, token: *token }
                }
                Migrating::HandedOver { id, peer, .. } => {
                    v2::Migrating::HandedOver { id: *id, peer: peer.clone() }
                }
            }),
        };
        serde_json::to_writer(&mut bytes, &legacy)?;
    }
    check_encoded_size(bytes.len(), MAX_FIXED_RECORD_BYTES)?;
    Ok(bytes)
}

/// Encodes `value` at [`FORMAT.current`] (test/testing helper only; production callers must use
/// [`encode_for_storage`] or [`encode_entry_for_storage`], doc-28).
#[cfg(any(test, feature = "testing"))]
pub fn encode(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    encode_for_storage(value, formats::gates::CURRENT_STORAGE)
}

async fn read_bounded<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<T>, Error> {
    let meta = match aio::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::new(err).context(format!("reading {}", path.display()))),
    };
    if !meta.is_file() {
        bail!("reading {}: not a regular file", path.display());
    }
    if meta.len() > max_bytes {
        bail!("reading {}: {} bytes exceeds {max_bytes} byte limit", path.display(), meta.len());
    }
    let mut opts = aio::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match opts.open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::new(err).context(format!("reading {}", path.display()))),
    };
    let fd_meta = file.metadata().await.with_context(|| format!("reading {}", path.display()))?;
    if !fd_meta.is_file() {
        bail!("reading {}: not a regular file", path.display());
    }
    if fd_meta.len() > max_bytes {
        bail!("reading {}: {} bytes exceeds {max_bytes} byte limit", path.display(), fd_meta.len());
    }
    let first_limit = MAX_HEADER_LINE_BYTES.min(max_bytes.saturating_add(1));
    let mut buf = Vec::with_capacity(fd_meta.len().min(first_limit) as usize);
    let n = file
        .read_to_end_bounded(&mut buf, first_limit)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    if n == 0 {
        return Err(Error::new(Format { found: String::new() })
            .context(format!("reading {}", path.display())));
    }
    let newline_pos = buf.iter().position(|&b| b == b'\n');
    let line = match newline_pos {
        Some(pos) => &buf[..pos],
        None => &buf[..],
    };
    let version =
        parse_header_version(line).with_context(|| format!("reading {}", path.display()))?;
    FORMAT.check(version).with_context(|| format!("reading {}", path.display()))?;
    let Some(pos) = newline_pos else {
        bail!("reading {}: truncated after header", path.display());
    };
    let header_end = pos + 1;
    if (n as u64) == first_limit && (buf.len() as u64) <= max_bytes {
        let remaining_limit = max_bytes.saturating_sub(buf.len() as u64);
        let more_cap = fd_meta.len().saturating_sub(buf.len() as u64).min(remaining_limit) as usize;
        buf.reserve(more_cap);
        file.read_to_end_bounded(&mut buf, remaining_limit.saturating_add(1))
            .await
            .with_context(|| format!("reading {}", path.display()))?;
    }
    if buf.len() as u64 > max_bytes {
        bail!("reading {}: grew past {max_bytes} byte limit", path.display());
    }
    Ok(Some(
        serde_json::from_slice(&buf[header_end..])
            .with_context(|| format!("reading {}", path.display()))?,
    ))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn parse_header_version(found: &[u8]) -> Result<u32, Error> {
    let version = std::str::from_utf8(found)
        // Invalid UTF-8 and malformed digits both mean a malformed header.
        .ok()
        .and_then(|line| formats::header_version(line, HEADER));
    let Some(version) = version else {
        let found = String::from_utf8_lossy(found).chars().take(64).collect();
        return Err(Error::new(Format { found }));
    };
    Ok(version)
}

/// Sealed trait for types stored in [`FORMAT`] files so [`decode`] enforces version-specific rules
/// (`v2` rejects unknown fields on [`Entry`], while `v3` keeps and validates them).
pub trait EphemeralRecord: Sized {
    fn decode_json(version: u32, json: &[u8]) -> Result<Self, Error>;
}

impl EphemeralRecord for u64 {
    fn decode_json(_version: u32, json: &[u8]) -> Result<Self, Error> {
        Ok(serde_json::from_slice(json)?)
    }
}

impl EphemeralRecord for CellId {
    fn decode_json(_version: u32, json: &[u8]) -> Result<Self, Error> {
        Ok(serde_json::from_slice(json)?)
    }
}

impl EphemeralRecord for Entry {
    fn decode_json(version: u32, json: &[u8]) -> Result<Self, Error> {
        match version {
            2 => {
                let legacy: v2::Entry = serde_json::from_slice(json)?;
                Ok(legacy.into())
            }
            3 => {
                let entry: Entry = serde_json::from_slice(json)?;
                entry.validate()?;
                Ok(entry)
            }
            _ => unreachable!("FORMAT.check enforces oldest..=current"),
        }
    }
}

/// Decodes a frozen [`FORMAT`] record from untrusted bytes, enforcing [`MAX_FIXED_RECORD_BYTES`].
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn decode<T: EphemeralRecord>(bytes: &[u8]) -> Result<T, Error> {
    if bytes.len() as u64 > MAX_FIXED_RECORD_BYTES {
        bail!(
            "ephemeral host record of {} bytes exceeds {MAX_FIXED_RECORD_BYTES} byte limit",
            bytes.len()
        );
    }
    let mut lines = bytes.splitn(2, |&byte| byte == b'\n');
    let found = lines.next().unwrap_or_default();
    let version = parse_header_version(found)?;
    let version = FORMAT.check(version)?;
    let Some(json) = lines.next() else {
        bail!("ephemeral host record truncated after header");
    };
    T::decode_json(version, json)
}

fn is_staged_incarnation(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name == "incarnation.new" {
        return true;
    }
    name.strip_prefix("incarnation.new.").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn staged_path(path: &Path) -> Result<PathBuf, Error> {
    let mut name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} has no filename", path.display()))?
        .to_os_string();
    name.push(format!(".new.{:016x}", node_local::sim_random_u64().unwrap_or_else(rand::random)));
    Ok(path.with_file_name(name))
}

async fn write_durably(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    use aio::WriteStep;
    let staged = staged_path(path)?;
    let res = aio::write_durably(
        &staged,
        path,
        bytes,
        aio::Staging::Sequential,
        || path.parent().ok_or_else(|| anyhow::anyhow!("{} has no directory", path.display())),
        |step, err| {
            let context = match step {
                WriteStep::Create => format!("creating staged file {}", staged.display()),
                WriteStep::Write => format!("writing staged file {}", staged.display()),
                WriteStep::SyncFile => format!("syncing staged file {}", staged.display()),
                WriteStep::Rename => format!("renaming {} to {}", staged.display(), path.display()),
                WriteStep::SyncDir(dir) => format!("syncing directory {}", dir.display()),
            };
            Error::new(err).context(context)
        },
    )
    .await;
    if res.is_err() {
        // Best-effort cleanup of an uncommitted temp file on error.
        let _ = aio::remove_file(&staged).await;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The family's golden corpus (doc-28): each kind of file, each kind of entry, as every
    /// version from 2 wrote them, read by this build.
    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<Files>(env!("CARGO_MANIFEST_DIR"));
    }

    struct Files;

    fn golden_entry(migrating: Option<Migrating>) -> Entry {
        Entry {
            child: CellId { tenant: 0x2f, id: 0x1_0000_0001 },
            origin: Origin { parent: CellId { tenant: 0x2f, id: 7 }, at: 12, epoch: 3 },
            path: "/var/lib/cladefs/cells/c1".into(),
            bucket: "gs://cladefs-golden/cells".into(),
            epoch: 5,
            migrating,
            unknown: serde_json::Map::new(),
        }
    }

    impl formats::golden::Family for Files {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            let receiving =
                Migrating::Receiving { id: 0x51, token: u64::MAX, unknown: serde_json::Map::new() };
            let handed = Migrating::HandedOver {
                id: 0x52,
                peer: "10.0.0.7:7777".into(),
                unknown: serde_json::Map::new(),
            };
            fn encoded(value: &impl Serialize) -> Vec<u8> {
                encode(value).expect("encoding a corpus's file")
            }
            vec![
                ("incarnation", encoded(&0xfedc_ba98_7654_3211_u64)),
                (
                    "cell",
                    encode_entry_for_storage(&golden_entry(None), formats::gates::CURRENT_STORAGE)
                        .expect("cell"),
                ),
                (
                    "cell-receiving",
                    encode_entry_for_storage(
                        &golden_entry(Some(receiving)),
                        formats::gates::CURRENT_STORAGE,
                    )
                    .expect("cell-receiving"),
                ),
                (
                    "cell-handed-over",
                    encode_entry_for_storage(
                        &golden_entry(Some(handed)),
                        formats::gates::CURRENT_STORAGE,
                    )
                    .expect("cell-handed-over"),
                ),
                ("accepted", encoded(&CellId { tenant: 0x2f, id: 9 })),
            ]
        }

        fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
            if !bytes.starts_with(format!("{HEADER}{version}\n").as_bytes()) {
                return Err(format!("not a file of version {version}"));
            }
            match version {
                2 if case.starts_with("cell") => {
                    let json = bytes
                        .splitn(2, |&b| b == b'\n')
                        .nth(1)
                        .ok_or_else(|| "missing body".to_owned())?;
                    let legacy: v2::Entry =
                        serde_json::from_slice(json).map_err(|err| format!("{err:#}"))?;
                    Ok(format!("{legacy:#?}"))
                }
                2 | 3 => Self::read_as(case, bytes),
                _ => Err(format!("not a file of version {version}")),
            }
        }

        fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
            Self::read_as(case, bytes).map(drop)
        }
    }

    impl Files {
        fn read_as(case: &str, bytes: &[u8]) -> Result<String, String> {
            fn said<T: std::fmt::Debug>(decoded: Result<T, Error>) -> Result<String, String> {
                decoded.map(|value| format!("{value:#?}")).map_err(|err| format!("{err:#}"))
            }
            match case {
                "incarnation" => said(decode::<u64>(bytes)),
                "accepted" => said(decode::<CellId>(bytes)),
                _ if case.starts_with("cell") => said(decode::<Entry>(bytes)),
                _ => Err(format!("no file {case}")),
            }
        }
    }

    #[tokio::test]
    async fn hosts_keep_incarnation_and_refuse_corrupt_incarnation_files() {
        let dir = tempfile::tempdir().unwrap();
        let incarnation = open(dir.path()).await.unwrap().incarnation();
        assert_ne!(incarnation, 0);
        assert_eq!(incarnation & 1, 1);
        assert_eq!(open(dir.path()).await.unwrap().incarnation(), incarnation);

        let stale_inc = dir.path().join("incarnation.new.0000000000000003");
        aio::write(&stale_inc, b"stale").await.unwrap();
        let _reopened = open(dir.path()).await.unwrap();
        assert!(!aio::exists(&stale_inc).await.unwrap());

        let file = dir.path().join(INCARNATION);
        aio::write(&file, b"12345").await.unwrap();
        assert!(open(dir.path()).await.is_err());
        assert_eq!(aio::read(&file).await.unwrap(), b"12345");
    }

    /// Class test: unknown fields on `Entry` and both `Migrating` variants survive decode ->
    /// mutate -> encode under v3, while frozen v2 refuses unknown fields.
    #[test]
    fn entry_and_migrating_preserve_unknown_fields_across_rewrite() {
        for migrating in [
            None,
            Some(Migrating::Receiving { id: 1, token: 2, unknown: serde_json::Map::new() }),
            Some(Migrating::HandedOver {
                id: 3,
                peer: "10.0.0.2:7777".into(),
                unknown: serde_json::Map::new(),
            }),
        ] {
            let entry = golden_entry(migrating);
            let raw = encode_entry_for_storage(&entry, formats::gates::CURRENT_STORAGE).unwrap();
            let (header, body) = std::str::from_utf8(&raw).unwrap().split_once('\n').unwrap();
            assert_eq!(header, "cladefs ephemeral host 3");

            let mut value: serde_json::Value = serde_json::from_str(body).unwrap();
            value["future_entry_flag"] = serde_json::json!(true);
            value["future_nested"] = serde_json::json!({"a": [1, 2, 3], "s": "v"});
            if let Some(m) = value.get_mut("migrating").and_then(|v| v.as_object_mut()) {
                for inner in m.values_mut() {
                    if let Some(obj) = inner.as_object_mut() {
                        obj.insert("future_mig_note".into(), serde_json::json!("keep-me"));
                    }
                }
            }

            let with_unknown =
                format!("{HEADER}3\n{}", serde_json::to_string(&value).unwrap()).into_bytes();
            let mut decoded: Entry = decode(&with_unknown).unwrap();
            // Simulate a rewrite modifying a known field.
            decoded.epoch += 1;
            let rewritten =
                encode_entry_for_storage(&decoded, formats::gates::CURRENT_STORAGE).unwrap();
            let (_, rewritten_body) =
                std::str::from_utf8(&rewritten).unwrap().split_once('\n').unwrap();
            let rewritten_val: serde_json::Value = serde_json::from_str(rewritten_body).unwrap();
            let mut expected = value.clone();
            expected["epoch"] = serde_json::json!(entry.epoch + 1);
            assert_eq!(rewritten_val, expected);

            // Frozen v2 header with the same unknown fields must be refused.
            let v2_with_unknown =
                format!("{HEADER}2\n{}", serde_json::to_string(&value).unwrap()).into_bytes();
            assert!(decode::<Entry>(&v2_with_unknown).is_err());
        }
    }

    /// Storage ratchet boundary: storage 12 writes v2 and refuses unknown fields with
    /// `FormatGated`; storage 13 writes v3; storage 11 is refused as `BelowWriteFloor`.
    #[tokio::test]
    async fn storage_ratchet_gates_v2_vs_v3_and_incarnation_upgrade() {
        let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
        let current = formats::gates::CURRENT_STORAGE;

        assert_eq!(format_for_storage(floor).unwrap(), 2);
        assert_eq!(format_for_storage(current).unwrap(), 3);
        assert!(matches!(
            format_for_storage(floor - 1),
            Err(formats::gates::GateError::BelowWriteFloor { .. })
        ));

        let mut e = golden_entry(None);
        let v2_raw = encode_entry_for_storage(&e, floor).unwrap();
        assert!(v2_raw.starts_with(b"cladefs ephemeral host 2\n"));
        assert_eq!(decode::<Entry>(&v2_raw).unwrap(), e);

        e.unknown.insert("future".into(), serde_json::json!(1));
        let err = encode_entry_for_storage(&e, floor).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<bucket_cell::Error>(),
            Some(bucket_cell::Error::FormatGated { needed, gated, .. })
                if *needed == bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS && *gated == floor
        ));

        // Crash / reopen across storage 12 -> 13 upgrade on incarnation file.
        let dir = tempfile::tempdir().unwrap();
        let host_old = crate::Host::new();
        host_old
            .bucket_host()
            .ratchet()
            .load(formats::Gates { storage: floor, ..formats::Gates::current() })
            .unwrap();
        let opened_old = open_on(&host_old, dir.path()).await.unwrap();
        let raw_inc = aio::read(dir.path().join(INCARNATION)).await.unwrap();
        assert!(raw_inc.starts_with(b"cladefs ephemeral host 2\n"));
        let inc = opened_old.incarnation();
        drop(opened_old);

        let host_new = crate::Host::new();
        let opened_new = open_on(&host_new, dir.path()).await.unwrap();
        assert_eq!(opened_new.incarnation(), inc);
    }

    /// Trust-boundary & edge tests: colliding unknown keys, 0/1/64 unknown fields, exact size
    /// limit boundaries (`MAX - 1`, `MAX`, `MAX + 1`), and corrupt inputs.
    #[test]
    fn decode_and_encode_refuse_illegal_combinations_and_handle_edges() {
        let base = golden_entry(None);

        for key in ENTRY_KNOWN_FIELDS {
            let mut bad = base.clone();
            bad.unknown.insert(key.to_owned(), serde_json::json!(1));
            assert!(
                encode_entry_for_storage(&bad, formats::gates::CURRENT_STORAGE).is_err(),
                "known key {key} in Entry::unknown must be refused"
            );
        }
        for key in RECEIVING_KNOWN_FIELDS {
            let mut unknown = serde_json::Map::new();
            unknown.insert(key.to_owned(), serde_json::json!(1));
            let mut bad = base.clone();
            bad.migrating = Some(Migrating::Receiving { id: 1, token: 2, unknown });
            assert!(encode_entry_for_storage(&bad, formats::gates::CURRENT_STORAGE).is_err());
        }
        for key in HANDED_OVER_KNOWN_FIELDS {
            let mut unknown = serde_json::Map::new();
            unknown.insert(key.to_owned(), serde_json::json!(1));
            let mut bad = base.clone();
            bad.migrating = Some(Migrating::HandedOver { id: 1, peer: "p".into(), unknown });
            assert!(encode_entry_for_storage(&bad, formats::gates::CURRENT_STORAGE).is_err());
        }

        for count in [0usize, 1, 64] {
            let mut e = base.clone();
            for i in 0..count {
                e.unknown.insert(format!("k{i}"), serde_json::json!(i));
            }
            let raw = encode_entry_for_storage(&e, formats::gates::CURRENT_STORAGE).unwrap();
            assert_eq!(decode::<Entry>(&raw).unwrap(), e);
        }

        let mut probe = base.clone();
        probe.unknown.insert("pad".to_owned(), serde_json::json!(""));
        let overhead =
            encode_entry_for_storage(&probe, formats::gates::CURRENT_STORAGE).unwrap().len();
        for target in [
            (MAX_FIXED_RECORD_BYTES as usize) - 1,
            MAX_FIXED_RECORD_BYTES as usize,
            (MAX_FIXED_RECORD_BYTES as usize) + 1,
        ] {
            let mut e = base.clone();
            e.unknown.insert("pad".to_owned(), serde_json::json!("x".repeat(target - overhead)));
            let encoded = encode_entry_for_storage(&e, formats::gates::CURRENT_STORAGE);
            if target <= MAX_FIXED_RECORD_BYTES as usize {
                let raw = encoded.expect("within MAX_FIXED_RECORD_BYTES");
                assert_eq!(raw.len(), target);
                assert_eq!(decode::<Entry>(&raw).unwrap(), e);
            } else {
                assert!(encoded.is_err(), "past MAX_FIXED_RECORD_BYTES must fail encode");
                let mut raw = format!("{HEADER}3\n").into_bytes();
                serde_json::to_writer(&mut raw, &e).unwrap();
                assert_eq!(raw.len(), target);
                assert!(
                    decode::<Entry>(&raw).is_err(),
                    "past MAX_FIXED_RECORD_BYTES must fail decode"
                );
            }
        }
    }
}
