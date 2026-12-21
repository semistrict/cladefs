// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what cladefs keeps of its own in a cell directory, beside the cell's files
//! (TASK-160.13): what it was forked from ([`ancestry`]) and the cells marked public
//! ([`public_cells`]). Each record is written one way, durably
//! ([`write_on`], [`mark_public_on`]): whole or not at all, the file and its directory synced; or,
//! a fork's, into its cell's making, with its description ([`inherit`], board 7420). And each is
//! read by one rule: missing, it is none; unreadable, or not what it says, the cell's opening
//! fails with `EIO`, logged, rather than going on as if there were none, as a public base opening
//! private would (TASK-160.10).
//!
//! cladefs: the records are a family of formats of their own, frozen ([`FORMAT`], doc-28, board
//! 10044): every later build reads every version from 1 on. Each record says its version, its
//! first line [`HEADER`] and the version; the migration marker its `version` field; a public mark
//! is a name alone. `attached-bases`, which builds before the removal of shared volumes
//! (board 14527) wrote, stays in the corpus, read by its tests; no build reads it, and none writes
//! it.
//!
//! Version 2 (ungated at `storage` v13): the migration marker accepts unknown JSON fields and
//! keeps them across rewrites, and `ancestry` is JSON after its header line so both the record
//! and each ancestor entry keep unknown fields across forks and copies.

use crate::error::{Errno, Result};
use anyhow::{anyhow, bail};
use base32_id::{Padded, Short};
use local_cell::{Dir as _, File as _};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// The record naming the cells a cell was forked from, nearest first: in v1, a line of each's
/// cell (base 32) and directory; in v2, JSON after the header line so fields added by newer builds
/// are kept across forks and copies. A fork's directory is its own, its cell alone in it
/// (TASK-165.7): what it inherited of what cladefs keeps beside a cell ([`inherit`]).
const ANCESTRY: &str = "ancestry";

/// The prefix of the empty file marking a cell public, its cell in base 32 after it, padded.
const PUBLIC: &str = "public-";

/// cladefs's records in a cell directory, beside the cell's own (`local_cell::FORMAT`).
/// - 1 (board 10044): line-oriented `ancestry` and `#[serde(deny_unknown_fields)]` JSON `migrating`.
/// - 2 (ungated at `storage` v13): JSON `ancestry` and extensible JSON `migrating` preserving
///   unknown fields across rewrites and copies.
pub const FORMAT: formats::Format = formats::Format::new("cell records", 1, 2);

/// Returns the cell records format version to write for a bucket gated at `storage` (doc-28),
/// refusing any level outside `OLDEST_WRITABLE_STORAGE..=CURRENT_STORAGE`.
pub fn format_for_storage(storage: u32) -> std::result::Result<u32, formats::gates::GateError> {
    const _: () = assert!(
        formats::gates::OLDEST_WRITABLE_STORAGE == bucket_cell::layout::STORAGE_PEER_WAL
            && formats::gates::CURRENT_STORAGE == bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
        "storage ratchet floor/current moved: update cell_dir::format_for_storage"
    );
    formats::gates::check_writable_storage(storage)?;
    if storage >= bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS {
        Ok(FORMAT.current)
    } else {
        Ok(1)
    }
}

/// Maximum encoded size accepted for a migration marker file (64 KiB).
pub const MAX_MARKER_BYTES: usize = 64 << 10;

/// Maximum encoded size accepted for an `ancestry` file (1 MiB).
pub const MAX_ANCESTRY_BYTES: usize = 1 << 20;

/// What a record of lines starts with, its version after it.
const HEADER: &str = "cladefs cell records ";

/// Known JSON field names on a migration [`Marker`] file.
const MARKER_KNOWN_FIELDS: [&str; 5] = ["version", "migration", "peer", "incarnation", "token"];
/// Known JSON field names on an [`Ancestry`] record.
const ANCESTRY_KNOWN_FIELDS: [&str; 1] = ["entries"];
/// Known JSON field names on an [`AncestryEntry`].
const ANCESTRY_ENTRY_KNOWN_FIELDS: [&str; 2] = ["cell", "path"];

/// The version `line`, a record's first, says, if this build reads it.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn version_of(line: &str) -> std::result::Result<u32, String> {
    let refused = || format!("{line:?}, of no version of {FORMAT:?}");
    let version = formats::header_version(line, HEADER).ok_or_else(refused)?;
    FORMAT.check(version).map_err(|_| refused())
}

/// A line of what a cell was forked from (v1): its cell, in base 32, and its directory.
fn ancestry_line(line: &str) -> Option<(u64, PathBuf)> {
    let (cell, from) = line.split_once(' ')?;
    Some((base32_id::parse(cell)?, from.into()))
}

/// Boxed unknown JSON fields carried on extensible `cell records` and `ephemeral host` structs.
/// Costs one pointer (`8` bytes) and allocates nothing in the common empty case; `Debug` renders
/// as a map so golden snapshots match verbatim.
#[derive(Clone, Default, PartialEq)]
pub struct JsonUnknown(Option<Box<serde_json::Map<String, serde_json::Value>>>);

const _: () = assert!(std::mem::size_of::<JsonUnknown>() == std::mem::size_of::<usize>());

impl JsonUnknown {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.as_deref().into_iter().flat_map(|m| m.keys())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &serde_json::Value)> {
        self.0.as_deref().into_iter().flat_map(|m| m.iter())
    }

    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.0.as_deref().and_then(|m| m.get(key))
    }

    pub fn insert(&mut self, key: String, value: serde_json::Value) -> Option<serde_json::Value> {
        self.0.get_or_insert_with(|| Box::new(serde_json::Map::new())).insert(key, value)
    }
}

impl std::fmt::Debug for JsonUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl Serialize for JsonUnknown {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self.0.as_deref() {
            Some(map) => map.serialize(serializer),
            None => {
                use serde::ser::SerializeMap as _;
                serializer.serialize_map(Some(0))?.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for JsonUnknown {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let map = serde_json::Map::deserialize(deserializer)?;
        Ok(if map.is_empty() { Self(None) } else { Self(Some(Box::new(map))) })
    }
}

impl FromIterator<(String, serde_json::Value)> for JsonUnknown {
    fn from_iter<T: IntoIterator<Item = (String, serde_json::Value)>>(iter: T) -> Self {
        let map: serde_json::Map<String, serde_json::Value> = iter.into_iter().collect();
        if map.is_empty() { Self(None) } else { Self(Some(Box::new(map))) }
    }
}

impl std::ops::Index<&str> for JsonUnknown {
    type Output = serde_json::Value;

    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).expect("no entry found for key")
    }
}

/// One ancestor entry in a cell's [`Ancestry`] record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AncestryEntry {
    pub cell: u64,
    pub path: PathBuf,
    /// Fields added by newer builds, kept verbatim across forks and copies.
    #[serde(flatten, default)]
    pub unknown: JsonUnknown,
}

/// What a cell was forked from, nearest first, plus any unknown fields added by newer builds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ancestry {
    pub entries: Vec<AncestryEntry>,
    /// Fields added by newer builds, kept verbatim across forks and copies.
    #[serde(flatten, default)]
    pub unknown: JsonUnknown,
}

impl Ancestry {
    fn has_unknown(&self) -> bool {
        !self.unknown.is_empty() || self.entries.iter().any(|e| !e.unknown.is_empty())
    }

    /// Rejects unknown maps colliding with known field names on `self` or any entry.
    pub fn validate(&self) -> anyhow::Result<()> {
        for key in self.unknown.keys() {
            if ANCESTRY_KNOWN_FIELDS.contains(&key.as_str()) {
                bail!("cell records ancestry unknown collides with known field {key:?}");
            }
        }
        for entry in &self.entries {
            for key in entry.unknown.keys() {
                if ANCESTRY_ENTRY_KNOWN_FIELDS.contains(&key.as_str()) {
                    bail!("cell records ancestry entry unknown collides with known field {key:?}");
                }
            }
        }
        Ok(())
    }

    /// Encodes `self` for a bucket gated at `storage` (doc-28): writes format 2 JSON once
    /// `storage >= STORAGE_KEEP_UNKNOWN_FIELDS`, or frozen v1 lines at `OLDEST_WRITABLE_STORAGE`
    /// (refusing unknown fields with `FormatGated`).
    pub fn encode_for_storage(&self, storage: u32) -> anyhow::Result<Vec<u8>> {
        self.validate()?;
        let version = format_for_storage(storage)?;
        let bytes = if version >= 2 {
            let mut out = format!("{HEADER}{version}\n").into_bytes();
            serde_json::to_writer(&mut out, self)?;
            out
        } else {
            if self.has_unknown() {
                return Err(bucket_cell::Error::FormatGated {
                    family: "storage",
                    needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
                    gated: storage,
                }
                .into());
            }
            let mut text = format!("{HEADER}{version}\n");
            for entry in &self.entries {
                let display = entry.path.to_string_lossy();
                if display.contains('\n') || display.contains('\r') {
                    bail!("cell records v1 ancestry path cannot contain newlines");
                }
                text += &format!("{} {display}\n", Short(entry.cell));
            }
            text.into_bytes()
        };
        if bytes.len() > MAX_ANCESTRY_BYTES {
            bail!(
                "encoded cell records ancestry of {} bytes exceeds {MAX_ANCESTRY_BYTES} byte limit",
                bytes.len()
            );
        }
        Ok(bytes)
    }

    /// Decodes untrusted `ancestry` bytes (v1 lines or v2 JSON), enforcing [`MAX_ANCESTRY_BYTES`].
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        if bytes.len() > MAX_ANCESTRY_BYTES {
            bail!(
                "cell records ancestry of {} bytes exceeds {MAX_ANCESTRY_BYTES} byte limit",
                bytes.len()
            );
        }
        let text = std::str::from_utf8(bytes)?;
        let (first, rest) = match text.split_once('\n') {
            Some((first, rest)) => (first.strip_suffix('\r').unwrap_or(first), Some(rest)),
            None => (text.strip_suffix('\r').unwrap_or(text), None),
        };
        let version = version_of(first).map_err(|why| anyhow!("{why}"))?;
        match version {
            1 => {
                let mut entries = Vec::new();
                if let Some(rest) = rest {
                    for line in rest.lines() {
                        let (cell, path) =
                            ancestry_line(line).ok_or_else(|| anyhow!("{line:?}"))?;
                        entries.push(AncestryEntry { cell, path, unknown: JsonUnknown::new() });
                    }
                }
                Ok(Self { entries, unknown: JsonUnknown::new() })
            }
            2 => {
                let body = rest.ok_or_else(|| anyhow!("ancestry v2 truncated after header"))?;
                let ancestry: Self = serde_json::from_str(body)?;
                ancestry.validate()?;
                Ok(ancestry)
            }
            _ => unreachable!("FORMAT.check enforces oldest..=current"),
        }
    }
}

/// Writes `text` as the record `name` in `dir` on `local`, durably: whole or not at all, by a
/// file written and synced beside it, renamed over it, the directory synced after.
/// cladefs: through the cell directory, as every change to it is (`Dir::replace`, TASK-539.3).
pub fn write_on(
    local: &std::sync::Arc<local_cell::Host>,
    dir: &Path,
    name: &str,
    text: &str,
) -> io::Result<()> {
    let dir = local_cell::HostDir::new_on(local, dir)?;
    dir.replace(name, text.as_bytes())?;
    dir.sync_dir("")
}

/// Makes the empty records `names` in `dir` on `local`, durably: each synced, then the directory;
/// one there already is left as it is. Through the cell directory, as every change to it is.
fn mark_on(
    local: &std::sync::Arc<local_cell::Host>,
    dir: &Path,
    names: impl IntoIterator<Item = String>,
) -> io::Result<()> {
    let dir = local_cell::HostDir::new_on(local, dir)?;
    for name in names {
        match dir.create(&name, false) {
            Ok(file) => file.sync()?,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    dir.sync_dir("")
}

fn check_read_meta(
    dir: &Path,
    what: &str,
    max_bytes: usize,
    meta: &host_fs::Metadata,
) -> Result<()> {
    if !meta.is_file() {
        log::error!("cladefs: {what} of {} is not a regular file", dir.display());
        return Err(Errno::EIO);
    }
    if meta.len() > max_bytes as u64 {
        log::error!(
            "cladefs: {what} of {} is {} bytes, past {max_bytes}",
            dir.display(),
            meta.len()
        );
        return Err(Errno::EIO);
    }
    Ok(())
}

fn finish_read_bytes(
    dir: &Path,
    what: &str,
    max_bytes: usize,
    result: io::Result<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    match result {
        Ok(bytes) => {
            if bytes.len() > max_bytes {
                log::error!("cladefs: {what} of {} grew past {max_bytes} bytes", dir.display());
                return Err(Errno::EIO);
            }
            Ok(Some(bytes))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            log::error!("cladefs: reading {what} of {}: {err}", dir.display());
            Err(Errno::EIO)
        }
    }
}

/// The record `name` in `dir`: none if it isn't there; `EIO`, logged, saying what it is (`what`),
/// if it can't be read or exceeds `max_bytes`.
fn read_bytes(dir: &Path, name: &str, what: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let path = dir.join(name);
    // sync host_fs: synchronous helper for `ancestry`; async callers use `read_bytes_async`.
    let meta = match host_fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            log::error!("cladefs: reading {what} of {}: {err}", dir.display());
            return Err(Errno::EIO);
        }
    };
    check_read_meta(dir, what, max_bytes, &meta)?;
    // sync host_fs: synchronous helper for `ancestry`/`Marker`; async callers use `read_bytes_async`.
    finish_read_bytes(dir, what, max_bytes, host_fs::read(&path))
}

/// Async counterpart to [`read_bytes`] using `host_fs::aio`.
async fn read_bytes_async(
    dir: &Path,
    name: &str,
    what: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let path = dir.join(name);
    let meta = match host_fs::aio::symlink_metadata(&path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            log::error!("cladefs: reading {what} of {}: {err}", dir.display());
            return Err(Errno::EIO);
        }
    };
    check_read_meta(dir, what, max_bytes, &meta)?;
    finish_read_bytes(dir, what, max_bytes, host_fs::aio::read(&path).await)
}

/// `EIO`, logged, for `err`, doing `what` to the cell in `dir`.
fn failed(dir: &Path, what: &str, err: io::Error) -> Errno {
    log::error!("cladefs: {what} of {}: {err}", dir.display());
    Errno::EIO
}

fn decode_ancestry_opt(dir: &Path, bytes: Option<Vec<u8>>) -> Result<Ancestry> {
    let Some(bytes) = bytes else { return Ok(Ancestry::default()) };
    Ancestry::decode(&bytes).map_err(|said| {
        log::error!("cladefs: {} says {said:#} of what it was forked from", dir.display());
        Errno::EIO
    })
}

/// The ancestry record of the cell in `dir`, including any unknown fields preserved from newer
/// builds: empty if it is no fork.
pub fn ancestry_record(dir: &Path) -> Result<Ancestry> {
    let bytes = read_bytes(dir, ANCESTRY, "what it was forked from", MAX_ANCESTRY_BYTES)?;
    decode_ancestry_opt(dir, bytes)
}

/// Async counterpart to [`ancestry_record`] using `host_fs::aio`.
pub async fn ancestry_record_async(dir: &Path) -> Result<Ancestry> {
    let bytes =
        read_bytes_async(dir, ANCESTRY, "what it was forked from", MAX_ANCESTRY_BYTES).await?;
    decode_ancestry_opt(dir, bytes)
}

/// The cells the cell in `dir` was forked from, nearest first: none, if it is no fork.
pub fn ancestry(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    Ok(ancestry_record(dir)?.entries.into_iter().map(|entry| (entry.cell, entry.path)).collect())
}

/// Async counterpart to [`ancestry`] using `host_fs::aio`.
pub async fn ancestry_async(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    Ok(ancestry_record_async(dir)
        .await?
        .entries
        .into_iter()
        .map(|entry| (entry.cell, entry.path))
        .collect())
}

fn parse_public_cell_name(name: &std::ffi::OsStr) -> Option<u64> {
    name.to_str().and_then(|name| name.strip_prefix(PUBLIC)).and_then(base32_id::parse_padded)
}

/// The cells of the cell in `dir` marked public; `EIO`, logged, if its directory can't be
/// listed, as with as many files open as the process may: read as none, a public base would open
/// private, its writer's (TASK-160.10).
pub fn public_cells(dir: &Path) -> Result<BTreeSet<u64>> {
    let listed = || -> io::Result<_> {
        fail::fail_point!("extents::public_cells", |_| {
            Err(io::Error::from_raw_os_error(libc::EMFILE))
        });
        let mut public = BTreeSet::new();
        // sync host_fs: synchronous helper for `inherit` inside `Making`; async callers use
        // `public_cells_async`.
        for entry in host_fs::read_dir(dir)? {
            if let Some(cell) = parse_public_cell_name(&entry?.file_name()) {
                public.insert(cell);
            }
        }
        Ok(public)
    };
    listed().map_err(|err| failed(dir, "listing the public cells", err))
}

/// Async counterpart to [`public_cells`] using `host_fs::aio`.
pub async fn public_cells_async(dir: &Path) -> Result<BTreeSet<u64>> {
    let listed = async {
        fail::fail_point!("extents::public_cells", |_| {
            Err(io::Error::from_raw_os_error(libc::EMFILE))
        });
        let mut public = BTreeSet::new();
        let mut entries = host_fs::aio::read_dir(dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            if let Some(cell) = parse_public_cell_name(&entry.file_name()) {
                public.insert(cell);
            }
        }
        Ok(public)
    }
    .await;
    listed.map_err(|err| failed(dir, "listing the public cells", err))
}

/// Marks `cells` public in the cell in `dir` on `local`, durably.
pub fn mark_public_on(
    local: &std::sync::Arc<local_cell::Host>,
    dir: &Path,
    cells: &[u64],
) -> Result<()> {
    mark_on(local, dir, cells.iter().map(|&cell| public(cell)))
        .map_err(|err| failed(dir, "marking cells public", err))
}

#[cfg(all(test, not(madsim)))]
pub fn mark_public(dir: &Path, cells: &[u64]) -> Result<()> {
    mark_public_on(crate::Host::process().local(), dir, cells)
}

/// The name of the record marking `cell` public.
fn public(cell: u64) -> String {
    format!("{PUBLIC}{}", Padded(cell))
}

/// What a fork of the cell in `from`, of `cell`, forked from `forked_from` itself, inherits of
/// what cladefs keeps beside it, written into the making of its child's cell, `making`, before the
/// child's description, durable with it at once (board 7420): the cells marked public, its own and
/// those it inherited from, whose pages the fork's are of the default arena for; and what it was
/// forked from, it nearest (TASK-165.7), preserving unknown fields carried by `forked_from`.
/// Written plainly, not each whole or not at all: a crash before the child is made whole leaves
/// its directory for deleting.
pub fn inherit(
    from: &Path,
    cell: u64,
    forked_from: &Ancestry,
    making: &mut local_cell::Making<'_, local_cell::HostDir>,
) -> Result<()> {
    let to = making.dir().path().to_owned();
    let storage = making
        .dir()
        .host()
        .map_or(formats::gates::CURRENT_STORAGE, |host| host.bucket().ratchet().storage());
    let mut write = |name: &str, bytes: &[u8], what: &str| {
        making.write(name, bytes).map_err(|err| {
            log::error!("cladefs: {what} of {}: {err:#}", to.display());
            Errno::EIO
        })
    };
    for public_cell in public_cells(from)? {
        write(&public(public_cell), b"", "marking cells public")?;
    }
    // sync host_fs: `inherit` runs inside synchronous `Making` callbacks during cell fork.
    let from = host_fs::canonicalize(&from)
        .map_err(|err| failed(from, "finding the cell directory", err))?;
    let mut entries = Vec::with_capacity(forked_from.entries.len().saturating_add(1));
    entries.push(AncestryEntry { cell, path: from, unknown: JsonUnknown::new() });
    entries.extend(forked_from.entries.iter().cloned());
    let ancestry = Ancestry { entries, unknown: forked_from.unknown.clone() };
    let encoded = ancestry.encode_for_storage(storage).map_err(|err| {
        log::error!("cladefs: encoding what {} was forked from: {err:#}", to.display());
        Errno::EIO
    })?;
    write(ANCESTRY, &encoded, "recording what it was forked from")
}

/// A version has no parent directory to record in local ancestry.
pub(crate) fn inherit_version(
    cells: &BTreeSet<u64>,
    making: &mut local_cell::Making<'_, local_cell::HostDir>,
) -> anyhow::Result<()> {
    for &cell in cells {
        making.write(&public(cell), b"")?;
    }
    Ok(())
}

/// What the cell in `to` inherits of the cell in `from` that its guest reads: the cells marked
/// public, its own and those it inherited from ([`inherit`]).
pub fn inherit_public_on(
    local: &std::sync::Arc<local_cell::Host>,
    from: &Path,
    to: &Path,
) -> Result<()> {
    fail::fail_point!("cell_dir::inherit_public", |_| Err(Errno::EIO));
    let public: Vec<u64> = public_cells(from)?.into_iter().collect();
    if !public.is_empty() {
        mark_public_on(local, to, &public)?;
    }
    Ok(())
}

/// What a cell given up to a migration says of it, in its marker: what asking the target again
/// takes, after a restart too.
#[derive(Clone, Debug, PartialEq)]
pub struct Marker {
    pub migration: u64,
    pub peer: String,
    pub incarnation: u64,
    pub token: u64,
    /// Fields added by newer builds, kept verbatim across v2 rewrites.
    pub unknown: JsonUnknown,
}

/// Frozen format 1 marker file: `#[serde(deny_unknown_fields)]` preserved for decoding version 1
/// markers and encoding at `OLDEST_WRITABLE_STORAGE` (doc-28, board 10044).
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerFileV1 {
    version: u32,
    migration: u64,
    peer: String,
    incarnation: u64,
    token: u64,
}

/// Format 2 marker file: accepts and preserves unknown JSON fields.
#[derive(Debug, Serialize, Deserialize)]
struct MarkerFileV2 {
    version: u32,
    migration: u64,
    peer: String,
    incarnation: u64,
    token: u64,
    #[serde(flatten, default)]
    unknown: JsonUnknown,
}

impl Marker {
    /// Rejects unknown maps colliding with known field names.
    pub fn validate(&self) -> anyhow::Result<()> {
        for key in self.unknown.keys() {
            if MARKER_KNOWN_FIELDS.contains(&key.as_str()) {
                bail!("cell records marker unknown collides with known field {key:?}");
            }
        }
        Ok(())
    }

    /// Encodes `self` for a bucket gated at `storage` (doc-28): writes format 2 once
    /// `storage >= STORAGE_KEEP_UNKNOWN_FIELDS`, or frozen format 1 at `OLDEST_WRITABLE_STORAGE`
    /// (refusing unknown fields with `FormatGated`).
    pub fn bytes_for_storage(&self, storage: u32) -> anyhow::Result<Vec<u8>> {
        self.validate()?;
        let version = format_for_storage(storage)?;
        let bytes = if version >= 2 {
            let file = MarkerFileV2 {
                version,
                migration: self.migration,
                peer: self.peer.clone(),
                incarnation: self.incarnation,
                token: self.token,
                unknown: self.unknown.clone(),
            };
            serde_json::to_vec(&file)?
        } else {
            if !self.unknown.is_empty() {
                return Err(bucket_cell::Error::FormatGated {
                    family: "storage",
                    needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
                    gated: storage,
                }
                .into());
            }
            let file = MarkerFileV1 {
                version,
                migration: self.migration,
                peer: self.peer.clone(),
                incarnation: self.incarnation,
                token: self.token,
            };
            serde_json::to_vec(&file)?
        };
        if bytes.len() > MAX_MARKER_BYTES {
            bail!(
                "encoded cell records marker of {} bytes exceeds {MAX_MARKER_BYTES} byte limit",
                bytes.len()
            );
        }
        Ok(bytes)
    }

    /// Its file's bytes at [`FORMAT.current`] (test/testing helper only; production callers must
    /// use [`Self::bytes_for_storage`], doc-28).
    #[cfg(any(test, feature = "testing"))]
    pub fn bytes(&self) -> Vec<u8> {
        self.bytes_for_storage(formats::gates::CURRENT_STORAGE).expect("a marker serializes")
    }

    /// The marker `bytes`, its file's, say: refused if exceeding [`MAX_MARKER_BYTES`], of a
    /// version this build doesn't read (its version read first, whatever follows), or (for v1)
    /// naming a field it doesn't know.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn read(bytes: &[u8]) -> anyhow::Result<Self> {
        if bytes.len() > MAX_MARKER_BYTES {
            bail!(
                "cell records marker of {} bytes exceeds {MAX_MARKER_BYTES} byte limit",
                bytes.len()
            );
        }
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let Version { version } = serde_json::from_slice(bytes)?;
        let version = FORMAT.check(version)?;
        match version {
            1 => {
                let MarkerFileV1 { migration, peer, incarnation, token, .. } =
                    serde_json::from_slice(bytes)?;
                Ok(Marker { migration, peer, incarnation, token, unknown: JsonUnknown::new() })
            }
            2 => {
                let MarkerFileV2 { migration, peer, incarnation, token, unknown, .. } =
                    serde_json::from_slice(bytes)?;
                let marker = Marker { migration, peer, incarnation, token, unknown };
                marker.validate()?;
                Ok(marker)
            }
            _ => unreachable!("FORMAT.check enforces oldest..=current"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each record reads back as written; one missing is none; one not what it says, or that
    /// can't be read, is `EIO`; and a write leaves no file of its own beside the record.
    #[test]
    fn records_read_back_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        assert_eq!(ancestry(dir), Ok(Vec::new()));
        mark_public(dir, &[7, 9]).unwrap();
        assert_eq!(public_cells(dir), Ok(BTreeSet::from([7, 9])));
        let names: BTreeSet<String> = host_fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let expected = ["public-0000000000007", "public-0000000000009"];
        assert_eq!(names, expected.map(str::to_owned).into());

        host_fs::write(dir.join(ANCESTRY), format!("{HEADER}1\n1F /cells/base\n")).unwrap();
        assert_eq!(ancestry(dir), Err(Errno::EIO));
        // A record of a version this build doesn't read, or of none, as before records said
        // theirs, is EIO, never read as another's (doc-28).
        for first in ["cladefs cell records 3", "cladefs cell records 0", "1 /cells/base", ""] {
            host_fs::write(dir.join(ANCESTRY), format!("{first}\n1 /cells/base\n")).unwrap();
            assert_eq!(ancestry(dir), Err(Errno::EIO), "{first:?}");
        }
        host_fs::write(dir.join(ANCESTRY), format!("{HEADER}1\n1 /cells/base\n")).unwrap();
        assert_eq!(ancestry(dir), Ok(vec![(1, "/cells/base".into())]));
        host_fs::create_dir(dir.join("unreadable")).unwrap();
        assert_eq!(
            read_bytes(dir, "unreadable", "a directory", MAX_ANCESTRY_BYTES),
            Err(Errno::EIO)
        );
    }

    /// A fork inherits what is public and what its cell was forked from, its cell nearest.
    #[test]
    fn forks_inherit_their_cells_records() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        mark_public(from.path(), &[5]).unwrap();
        let older = Ancestry {
            entries: vec![AncestryEntry {
                cell: 3,
                path: PathBuf::from("/cells/grandparent"),
                unknown: JsonUnknown::new(),
            }],
            unknown: JsonUnknown::new(),
        };
        let cell = local_cell::CellId { tenant: 0, id: 6 };
        let description = local_cell::Description { block_size: 4096, capacity: 1 << 20, cell };
        let made = local_cell::create_host_with(
            to.path(),
            description,
            "memory:///cells",
            bucket_cell::cell::Kind::RemovedFxfs,
            |making| Ok(inherit(from.path(), 4, &older, making)?),
        );
        made.unwrap();
        assert_eq!(public_cells(to.path()), Ok(BTreeSet::from([5])));
        let parent = host_fs::canonicalize(&from.path()).unwrap();
        assert_eq!(ancestry(to.path()), Ok(vec![(4, parent), (3, "/cells/grandparent".into())]));
    }

    /// board 5388: if copying public markers into a version directory fails,
    /// `OpenCell::create_at_version_with_on` discards the unmade directory rather than leaving it
    /// marked made; retrying succeeds with the public markers intact.
    #[test]
    fn failed_public_inheritance_discards_version_dir_and_retry_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let to = dir.path().join("version");
        host_fs::create_dir(&from).unwrap();
        let host = crate::Host::process();
        mark_public(&from, &[7]).unwrap();

        let cell = local_cell::CellId { tenant: 1, id: 9 };
        let desc = local_cell::Description { block_size: 4096, capacity: 1 << 20, cell };

        // Fail inheritance once: the version directory must be discarded, not left marked made.
        fail::cfg("cell_dir::inherit_public", "1*return->off").unwrap();
        let first = crate::OpenCell::create_at_version_with_on(
            host,
            &to,
            ("memory:///cells", bucket_cell::cell::Kind::RemovedFxfs),
            desc,
            1,
            || inherit_public_on(host.local(), &from, &to).map_err(crate::Error::new),
        );
        assert!(first.is_err(), "expected injected inheritance failure");
        assert!(
            !host_fs::exists(&to).unwrap(),
            "failed version dir must be discarded, not marked made"
        );

        // Retrying succeeds and preserves the public markers.
        crate::OpenCell::create_at_version_with_on(
            host,
            &to,
            ("memory:///cells", bucket_cell::cell::Kind::RemovedFxfs),
            desc,
            1,
            || inherit_public_on(host.local(), &from, &to).map_err(crate::Error::new),
        )
        .unwrap();
        assert!(!local_cell::unmade_host_on(host.local(), &to).unwrap());
        assert_eq!(public_cells(&to), Ok(BTreeSet::from([7])));
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<Records>(env!("CARGO_MANIFEST_DIR"));
    }

    /// cladefs's records in a cell directory: what was attached (removed, board 14527), what a
    /// cell was forked from, and a migration's marker.
    struct Records;

    impl formats::golden::Family for Records {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            let ancestry = Ancestry {
                entries: vec![
                    AncestryEntry {
                        cell: 4,
                        path: "/cells/parent".into(),
                        unknown: JsonUnknown::new(),
                    },
                    AncestryEntry {
                        cell: 3,
                        path: "/cells/grandparent".into(),
                        unknown: JsonUnknown::new(),
                    },
                ],
                unknown: JsonUnknown::new(),
            };
            let marker = Marker {
                migration: 0x51,
                peer: "10.0.0.7:7777".to_owned(),
                incarnation: 0xfedc_ba98,
                token: u64::MAX,
                unknown: JsonUnknown::new(),
            };
            vec![
                (
                    "ancestry",
                    ancestry.encode_for_storage(formats::gates::CURRENT_STORAGE).expect("ancestry"),
                ),
                ("migrating", marker.bytes()),
            ]
        }

        fn written(version: u32, case: &str, bytes: &[u8]) -> std::result::Result<String, String> {
            match version {
                1 => Self::read_as_v1(case, bytes),
                2 => Self::read_as_v2(case, bytes),
                _ => Err(format!("no reader of version {version}")),
            }
        }

        fn read(case: &str, bytes: &[u8]) -> std::result::Result<(), String> {
            match case {
                "attached-bases" => {
                    let text = std::str::from_utf8(bytes).map_err(|err| err.to_string())?;
                    parse_lines_v1(text, attached_line).map(drop)
                }
                "ancestry" => Ancestry::decode(bytes).map(drop).map_err(|err| format!("{err:#}")),
                "migrating" => Marker::read(bytes).map(drop).map_err(|err| format!("{err:#}")),
                _ => Err(format!("no record {case}")),
            }
        }
    }

    fn parse_lines_v1<T>(
        text: &str,
        parse: impl Fn(&str) -> Option<T>,
    ) -> std::result::Result<Vec<T>, String> {
        let mut lines = text.lines();
        let first = lines.next().unwrap_or_default();
        version_of(first)?;
        lines.map(|line| parse(line).ok_or_else(|| format!("{line:?}"))).collect()
    }

    /// A line of `attached-bases`: its cells, in base 32, comma-separated, and its path.
    fn attached_line(line: &str) -> Option<(Vec<u64>, PathBuf)> {
        let (cells, base) = line.split_once(' ')?;
        let cells = cells.split(',').map(base32_id::parse);
        Some((cells.collect::<Option<_>>()?, base.into()))
    }

    impl Records {
        fn read_as_v1(case: &str, bytes: &[u8]) -> std::result::Result<String, String> {
            let text = || std::str::from_utf8(bytes).map_err(|err| err.to_string());
            match case {
                "attached-bases" => {
                    parse_lines_v1(text()?, attached_line).map(|r| format!("{r:#?}"))
                }
                "ancestry" => parse_lines_v1(text()?, ancestry_line).map(|r| format!("{r:#?}")),
                "migrating" => {
                    #[derive(Debug)]
                    #[allow(dead_code)]
                    struct Marker {
                        migration: u64,
                        peer: String,
                        incarnation: u64,
                        token: u64,
                    }
                    super::Marker::read(bytes)
                        .map(|m| {
                            format!(
                                "{:#?}",
                                Marker {
                                    migration: m.migration,
                                    peer: m.peer,
                                    incarnation: m.incarnation,
                                    token: m.token,
                                }
                            )
                        })
                        .map_err(|err| format!("{err:#}"))
                }
                _ => Err(format!("no record {case}")),
            }
        }

        fn read_as_v2(case: &str, bytes: &[u8]) -> std::result::Result<String, String> {
            match case {
                "ancestry" => Ancestry::decode(bytes)
                    .map(|a| format!("{a:#?}"))
                    .map_err(|err| format!("{err:#}")),
                "migrating" => {
                    Marker::read(bytes).map(|m| format!("{m:#?}")).map_err(|err| format!("{err:#}"))
                }
                _ => Err(format!("no record {case}")),
            }
        }
    }

    /// Class test: unknown fields on `Marker` survive decode -> modify -> encode, and unknown
    /// fields on `Ancestry` and `AncestryEntry` survive fork inheritance (`inherit`).
    #[test]
    fn marker_and_ancestry_preserve_unknown_fields_across_rewrite_and_fork() {
        // 1. Marker unknown fields survive rewrite, while v1 refuses them.
        let mut marker_json = serde_json::json!({
            "version": 2,
            "migration": 9,
            "peer": "10.0.0.1:7777",
            "incarnation": 11,
            "token": 13,
            "future_flag": true,
            "future_meta": {"a": [1, 2]}
        });
        let raw_v2 = serde_json::to_vec(&marker_json).unwrap();
        let mut decoded = Marker::read(&raw_v2).unwrap();
        decoded.token += 1;
        let rewritten = decoded.bytes_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
        let rewritten_json: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        marker_json["token"] = serde_json::json!(14);
        assert_eq!(rewritten_json, marker_json);

        let mut v1_json = marker_json.clone();
        v1_json["version"] = serde_json::json!(1);
        assert!(Marker::read(&serde_json::to_vec(&v1_json).unwrap()).is_err());

        // 2. Ancestry unknown fields on record and entries survive `inherit` across a fork.
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let parent_ancestry = format!(
            "{HEADER}2\n{}",
            serde_json::json!({
                "entries": [{
                    "cell": 3,
                    "path": "/cells/grandparent",
                    "future_entry_tag": "keep-entry"
                }],
                "future_record_tag": {"depth": 42}
            })
        );
        host_fs::write(from.path().join(ANCESTRY), parent_ancestry.as_bytes()).unwrap();
        let loaded = ancestry_record(from.path()).unwrap();
        assert_eq!(loaded.unknown["future_record_tag"], serde_json::json!({"depth": 42}));
        assert_eq!(loaded.entries[0].unknown["future_entry_tag"], serde_json::json!("keep-entry"));

        let cell = local_cell::CellId { tenant: 0, id: 6 };
        let desc = local_cell::Description { block_size: 4096, capacity: 1 << 20, cell };
        local_cell::create_host_with(
            to.path(),
            desc,
            "memory:///cells",
            bucket_cell::cell::Kind::Disk,
            |making| Ok(inherit(from.path(), 4, &loaded, making)?),
        )
        .unwrap();

        let child_ancestry = ancestry_record(to.path()).unwrap();
        assert_eq!(child_ancestry.entries.len(), 2);
        assert_eq!(child_ancestry.entries[0].cell, 4);
        assert_eq!(child_ancestry.entries[1].cell, 3);
        assert_eq!(
            child_ancestry.entries[1].unknown["future_entry_tag"],
            serde_json::json!("keep-entry")
        );
        assert_eq!(child_ancestry.unknown["future_record_tag"], serde_json::json!({"depth": 42}));
    }

    /// Storage ratchet boundary & mid-upgrade crash recovery across storage 12 -> 13.
    #[test]
    fn storage_ratchet_gates_v1_vs_v2_and_mid_upgrade_fork() {
        let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
        let current = formats::gates::CURRENT_STORAGE;

        assert_eq!(format_for_storage(floor).unwrap(), 1);
        assert_eq!(format_for_storage(current).unwrap(), 2);
        assert!(matches!(
            format_for_storage(floor - 1),
            Err(formats::gates::GateError::BelowWriteFloor { .. })
        ));

        let mut marker = Marker {
            migration: 1,
            peer: "10.0.0.1:1".into(),
            incarnation: 2,
            token: 3,
            unknown: JsonUnknown::new(),
        };
        let v1_bytes = marker.bytes_for_storage(floor).unwrap();
        let v1_val: serde_json::Value = serde_json::from_slice(&v1_bytes).unwrap();
        assert_eq!(v1_val["version"], serde_json::json!(1));
        assert_eq!(Marker::read(&v1_bytes).unwrap(), marker);

        marker.unknown.insert("extra".into(), serde_json::json!(true));
        assert!(matches!(
            marker.bytes_for_storage(floor).unwrap_err().downcast_ref::<bucket_cell::Error>(),
            Some(bucket_cell::Error::FormatGated { needed, gated, .. })
                if *needed == bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS && *gated == floor
        ));

        let mut anc = Ancestry {
            entries: vec![AncestryEntry {
                cell: 7,
                path: "/cells/a".into(),
                unknown: JsonUnknown::new(),
            }],
            unknown: JsonUnknown::new(),
        };
        let v1_anc = anc.encode_for_storage(floor).unwrap();
        assert!(v1_anc.starts_with(b"cladefs cell records 1\n"));
        assert_eq!(Ancestry::decode(&v1_anc).unwrap(), anc);

        anc.unknown.insert("extra".into(), serde_json::json!(1));
        assert!(matches!(
            anc.encode_for_storage(floor).unwrap_err().downcast_ref::<bucket_cell::Error>(),
            Some(bucket_cell::Error::FormatGated { needed, gated, .. })
                if *needed == bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS && *gated == floor
        ));

        // Mid-upgrade: parent wrote v1 ancestry before upgrade; child forks after ratcheting to
        // current storage and writes v2 ancestry while reading parent's v1 cleanly.
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        host_fs::write(from.path().join(ANCESTRY), &v1_anc).unwrap();
        let read_v1 = ancestry_record(from.path()).unwrap();
        let cell = local_cell::CellId { tenant: 0, id: 9 };
        let desc = local_cell::Description { block_size: 4096, capacity: 1 << 20, cell };
        local_cell::create_host_with(
            to.path(),
            desc,
            "memory:///cells",
            bucket_cell::cell::Kind::Disk,
            |making| Ok(inherit(from.path(), 8, &read_v1, making)?),
        )
        .unwrap();
        let raw_child = host_fs::read(to.path().join(ANCESTRY)).unwrap();
        assert!(raw_child.starts_with(b"cladefs cell records 2\n"));
        assert_eq!(ancestry_record(to.path()).unwrap().entries.len(), 2);
    }

    /// Trust-boundary & edge tests: colliding keys, 0/1/32 unknown fields, exact size limits and
    /// neighbours, corrupt inputs.
    #[test]
    fn decode_and_encode_refuse_illegal_combinations_and_handle_edges() {
        let base_marker = Marker {
            migration: 5,
            peer: "10.0.0.1:7777".into(),
            incarnation: 6,
            token: 7,
            unknown: JsonUnknown::new(),
        };
        for key in MARKER_KNOWN_FIELDS {
            let mut bad = base_marker.clone();
            bad.unknown.insert(key.to_owned(), serde_json::json!(1));
            assert!(bad.bytes_for_storage(formats::gates::CURRENT_STORAGE).is_err());
        }
        let mut probe = base_marker.clone();
        probe.unknown.insert("p".into(), serde_json::json!(""));
        let overhead = probe.bytes_for_storage(formats::gates::CURRENT_STORAGE).unwrap().len();
        for target in [MAX_MARKER_BYTES - 1, MAX_MARKER_BYTES, MAX_MARKER_BYTES + 1] {
            let mut m = base_marker.clone();
            m.unknown.insert("p".into(), serde_json::json!("a".repeat(target - overhead)));
            let res = m.bytes_for_storage(formats::gates::CURRENT_STORAGE);
            if target <= MAX_MARKER_BYTES {
                let raw = res.unwrap();
                assert_eq!(raw.len(), target);
                assert_eq!(Marker::read(&raw).unwrap(), m);
            } else {
                assert!(res.is_err());
                let raw = serde_json::to_vec(&MarkerFileV2 {
                    version: 2,
                    migration: m.migration,
                    peer: m.peer.clone(),
                    incarnation: m.incarnation,
                    token: m.token,
                    unknown: m.unknown.clone(),
                })
                .unwrap();
                assert_eq!(raw.len(), target);
                assert!(Marker::read(&raw).is_err());
            }
        }

        let mut bad_anc = Ancestry::default();
        bad_anc.unknown.insert("entries".into(), serde_json::json!([]));
        assert!(bad_anc.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

        for key in ANCESTRY_ENTRY_KNOWN_FIELDS {
            let mut unknown = JsonUnknown::new();
            unknown.insert(key.to_owned(), serde_json::json!(1));
            let bad = Ancestry {
                entries: vec![AncestryEntry { cell: 1, path: "/a".into(), unknown }],
                unknown: JsonUnknown::new(),
            };
            assert!(bad.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());
        }

        for count in [0usize, 1, 32] {
            let anc = Ancestry {
                entries: vec![AncestryEntry {
                    cell: 1,
                    path: "/cells/a".into(),
                    unknown: (0..count).map(|i| (format!("ek{i}"), serde_json::json!(i))).collect(),
                }],
                unknown: (0..count).map(|i| (format!("tk{i}"), serde_json::json!(i))).collect(),
            };
            let raw = anc.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
            assert_eq!(Ancestry::decode(&raw).unwrap(), anc);
        }

        let mut anc_probe = Ancestry::default();
        anc_probe.unknown.insert("p".into(), serde_json::json!(""));
        let anc_overhead =
            anc_probe.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap().len();
        for target in [MAX_ANCESTRY_BYTES - 1, MAX_ANCESTRY_BYTES, MAX_ANCESTRY_BYTES + 1] {
            let mut a = Ancestry::default();
            a.unknown.insert("p".into(), serde_json::json!("b".repeat(target - anc_overhead)));
            let res = a.encode_for_storage(formats::gates::CURRENT_STORAGE);
            if target <= MAX_ANCESTRY_BYTES {
                let raw = res.unwrap();
                assert_eq!(raw.len(), target);
                assert_eq!(Ancestry::decode(&raw).unwrap(), a);
            } else {
                assert!(res.is_err());
                let mut raw = format!("{HEADER}2\n").into_bytes();
                serde_json::to_writer(&mut raw, &a).unwrap();
                assert_eq!(raw.len(), target);
                assert!(Ancestry::decode(&raw).is_err());
            }
        }
    }
}
