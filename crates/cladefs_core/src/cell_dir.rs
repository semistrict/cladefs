// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what cladefs keeps of its own in a cell directory, beside the cell's files
//! (TASK-160.13): what it was forked from ([`ancestry`]) and the cells marked public
//! ([`public_cells`]). Each record is written one way, durably
//! ([`write`], [`mark`]): whole or not at all, the file and its directory synced; or, a fork's,
//! into its cell's making, with its description ([`inherit`], board 7420). And each is read
//! by one rule ([`read`]): missing, it is none; unreadable, or not what it says, the cell's opening
//! fails with `EIO`, logged, rather than going on as if there were none, as a public base opening
//! private would (TASK-160.10).
//!
//! cladefs: the records are a family of formats of their own, frozen ([`FORMAT`], doc-28): every
//! later build reads every version from its oldest on. Each record says its version, its first
//! line [`HEADER`] and the version; what a hand-over says of a directory ([`HandOver`]), in JSON, its
//! `version` field; a public mark is a name alone.

use crate::error::{Errno, Result};
use base32_id::{Padded, Short};
use local_cell::{Dir as _, File as _};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// The record naming the cells a cell was forked from, nearest first: a line of each's cell,
/// in base 32, and directory, as of the fork. A fork's directory is its own, its cell alone
/// in it (TASK-165.7): what it inherited of what cladefs keeps beside a cell ([`inherit`]).
const ANCESTRY: &str = "ancestry";

/// The prefix of the empty file marking a cell public, its cell in base 32 after it, padded.
const PUBLIC: &str = "public-";

/// cladefs's records in a cell directory, beside the cell's own (`local_cell::FORMAT`).
pub const FORMAT: formats::Format = formats::Format::new("cell records", 1, 1);

/// What a record of lines starts with, its version after it.
const HEADER: &str = "cladefs cell records ";

/// The first line of a record of lines this build writes.
fn header() -> String {
    format!("{HEADER}{}\n", FORMAT.current)
}

/// The version `line`, a record's first, says, if this build reads it.
fn version_of(line: &str) -> std::result::Result<u32, String> {
    let refused = || format!("{line:?}, of no version of {FORMAT:?}");
    let version = formats::header_version(line, HEADER).ok_or_else(refused)?;
    FORMAT.check(version).map_err(|_| refused())
}

/// The lines of `text`, a record of lines, after its header, each as `parse` reads it: none if its
/// header says no version this build reads, or a line doesn't read; the line, or the header, that
/// doesn't, its error.
fn parse_lines<T>(text: &str, parse: impl Fn(&str) -> Option<T>) -> Result<Vec<T>, String> {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    version_of(first)?;
    lines.map(|line| parse(line).ok_or_else(|| format!("{line:?}"))).collect()
}

/// A line of what a cell was forked from: its cell, in base 32, and its directory.
fn ancestry_line(line: &str) -> Option<(u64, PathBuf)> {
    let (cell, from) = line.split_once(' ')?;
    Some((base32_id::parse(cell)?, from.into()))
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

fn finish_read(dir: &Path, what: &str, result: io::Result<String>) -> Result<Option<String>> {
    match result {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            log::error!("cladefs: reading {what} of {}: {err}", dir.display());
            Err(Errno::EIO)
        }
    }
}

/// The record `name` in `dir`: none if it isn't there; `EIO`, logged, saying what it is (`what`),
/// if it can't be read.
fn read(dir: &Path, name: &str, what: &str) -> Result<Option<String>> {
    // sync host_fs: synchronous helper for `ancestry`; async callers use `ancestry_async`.
    finish_read(dir, what, host_fs::read_to_string(dir.join(name)))
}

/// Async counterpart to [`read`] using `host_fs::aio`.
async fn read_async(dir: &Path, name: &str, what: &str) -> Result<Option<String>> {
    finish_read(dir, what, host_fs::aio::read_to_string(dir.join(name)).await)
}

fn parse_record_lines<T>(
    dir: &Path,
    what: &str,
    text: Option<String>,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>> {
    let Some(text) = text else { return Ok(Vec::new()) };
    parse_lines(&text, parse).map_err(|said| {
        log::error!("cladefs: {} says {said} of {what}", dir.display());
        Errno::EIO
    })
}

/// The lines of the record `name` in `dir`, each as `parse` reads it: `EIO`, logged, for one it
/// can't.
fn lines<T>(
    dir: &Path,
    name: &str,
    what: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>> {
    parse_record_lines(dir, what, read(dir, name, what)?, parse)
}

/// `EIO`, logged, for `err`, doing `what` to the cell in `dir`.
fn failed(dir: &Path, what: &str, err: io::Error) -> Errno {
    log::error!("cladefs: {what} of {}: {err}", dir.display());
    Errno::EIO
}

/// The cells the cell in `dir` was forked from, nearest first: none, if it is no fork.
pub fn ancestry(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    lines(dir, ANCESTRY, "what it was forked from", ancestry_line)
}

/// Async counterpart to [`ancestry`] using `host_fs::aio`.
pub async fn ancestry_async(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let text = read_async(dir, ANCESTRY, "what it was forked from").await?;
    parse_record_lines(dir, "what it was forked from", text, ancestry_line)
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
    list_public(dir).await.map_err(|err| failed(dir, "listing the public cells", err))
}

/// Those of a cell whose directory may go meanwhile, as one that a hand-over left does: none once it
/// is gone, as on a host that never had it.
pub async fn public_cells_if_there(dir: &Path) -> Result<BTreeSet<u64>> {
    match list_public(dir).await {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        listed => listed.map_err(|err| failed(dir, "listing the public cells", err)),
    }
}

async fn list_public(dir: &Path) -> io::Result<BTreeSet<u64>> {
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
/// forked from, it nearest (TASK-165.7). Written plainly, not each whole or not at all: a crash before
/// the child is made whole leaves its directory for deleting.
pub fn inherit(
    from: &Path,
    cell: u64,
    forked_from: &[(u64, PathBuf)],
    making: &mut local_cell::Making<'_, local_cell::HostDir>,
) -> Result<()> {
    let to = making.dir().path().to_owned();
    let mut write = |name: &str, text: &str, what: &str| {
        making.write(name, text.as_bytes()).map_err(|err| {
            log::error!("cladefs: {what} of {}: {err:#}", to.display());
            Errno::EIO
        })
    };
    for public_cell in public_cells(from)? {
        write(&public(public_cell), "", "marking cells public")?;
    }
    // sync host_fs: `inherit` runs inside synchronous `Making` callbacks during cell fork.
    let from = host_fs::canonicalize(&from)
        .map_err(|err| failed(from, "finding the cell directory", err))?;
    let ancestry: Vec<_> = [(cell, from)].into_iter().chain(forked_from.iter().cloned()).collect();
    write(ANCESTRY, &ancestry_text(&ancestry), "recording what it was forked from")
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

/// The record of `ancestry`, nearest first, as [`ancestry`] reads it.
fn ancestry_text(ancestry: &[(u64, PathBuf)]) -> String {
    let mut text = header();
    for (cell, dir) in ancestry {
        text += &format!("{} {}\n", Short(*cell), dir.display());
    }
    text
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

/// The record of a cell directory closed for a hand-over, its cell offered to a target
/// ([`HandOver`]): there from before the target learns of the offer until the cell opens here
/// again.
pub const OFFERED: &str = "offered";

/// The record of a cell directory that a hand-over brought, or brings, which its cell's head may
/// not name ([`HandOver`]): the first file made in it, gone once the head names it.
pub const STAGED: &str = "staged";

/// The bytes of a [`HandOver`] record at most, more than any takes.
const HAND_OVER_MOST: u64 = 1 << 10;

/// What a hand-over says of a cell directory at its source ([`OFFERED`]) or its target
/// ([`STAGED`]), as `spec_models::handover` has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandOver {
    /// The hand-over's plan, by its digest.
    pub plan: [u8; 32],
    /// The writes of the cell's head as of the offer (`bucket_cell::head::handover::Offer`): none
    /// while a target still copies the directory, so that no move names it yet.
    pub swaps: Option<u64>,
    /// The incarnation of the target's host; 0 for a persistent cell's, which has none.
    pub target: u64,
    /// The digest of the closed directory's files; zeroes while a target still copies them.
    pub digest: [u8; 32],
}

/// A [`HandOver`] as its file holds it, in JSON: its version ([`FORMAT`]), then its fields, none
/// other.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandOverFile {
    version: u32,
    plan: [u8; 32],
    swaps: Option<u64>,
    target: u64,
    digest: [u8; 32],
}

impl HandOver {
    /// Its file's text.
    pub fn text(&self) -> String {
        let HandOver { plan, swaps, target, digest } = *self;
        let file = HandOverFile { version: FORMAT.current, plan, swaps, target, digest };
        serde_json::to_string(&file).expect("a hand-over serializes")
    }

    /// The hand-over `bytes`, its file's, say: refused if of a version this build doesn't read,
    /// its version read first, whatever follows, or naming a field it doesn't know.
    pub fn read(bytes: &[u8]) -> anyhow::Result<Self> {
        json_version(bytes)?;
        let HandOverFile { plan, swaps, target, digest, .. } = serde_json::from_slice(bytes)?;
        Ok(HandOver { plan, swaps, target, digest })
    }

    /// The record `name` ([`OFFERED`] or [`STAGED`]) of the cell directory `dir`: none if it has
    /// none, `EIO`, logged, if it can't be read.
    pub async fn of(dir: &Path, name: &str) -> Result<Option<Self>> {
        let path = dir.join(name);
        let bytes = async {
            let len = host_fs::aio::symlink_metadata(&path).await?.len();
            if len > HAND_OVER_MOST {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{len} bytes")));
            }
            host_fs::aio::read(&path).await
        }
        .await;
        match bytes {
            Ok(bytes) => Self::read(&bytes).map(Some).map_err(|err| {
                log::error!("cladefs: {} says no hand-over: {err:#}", path.display());
                Errno::EIO
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(failed(dir, "reading what a hand-over says", err)),
        }
    }

    /// Writes it as the record `name` of the cell directory `dir` on `local`, durably.
    pub fn write_on(
        &self,
        local: &std::sync::Arc<local_cell::Host>,
        dir: &Path,
        name: &str,
    ) -> Result<()> {
        write_on(local, dir, name, &self.text())
            .map_err(|err| failed(dir, "writing what a hand-over says", err))
    }
}

/// Takes the record `name` ([`OFFERED`] or [`STAGED`]) out of the cell directory `dir` on `local`,
/// if it has one. Not synced: brought back by a power loss, it says what the cell's head has
/// outlived, which its reader finds by the head.
pub fn unmark_on(local: &std::sync::Arc<local_cell::Host>, dir: &Path, name: &str) -> Result<()> {
    unmark_many_on(local, dir, &[name])
}

/// Like [`unmark_on`], removing each name in `names` in order through a single [`local_cell::HostDir`]
/// handle so callers removing multiple markers avoid scanning the directory twice.
pub fn unmark_many_on(
    local: &std::sync::Arc<local_cell::Host>,
    dir: &Path,
    names: &[&str],
) -> Result<()> {
    let opened = match local_cell::HostDir::new_on(local, dir) {
        Ok(opened) => opened,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(failed(dir, "ending what a hand-over says", err)),
    };
    for name in names {
        match opened.remove(name) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(failed(dir, "ending what a hand-over says", err)),
        }
    }
    Ok(())
}

/// Checks the version a record in JSON says, read before the rest of it, whatever that is.
fn json_version(bytes: &[u8]) -> anyhow::Result<()> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let Version { version } = serde_json::from_slice(bytes)?;
    FORMAT.check(version)?;
    Ok(())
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

        host_fs::write(dir.join(ANCESTRY), format!("{}1F /cells/base\n", header())).unwrap();
        assert_eq!(ancestry(dir), Err(Errno::EIO));
        // A record of a version this build doesn't read, or of none, as before records said
        // theirs, is EIO, never read as another's (doc-28).
        for first in ["cladefs cell records 2", "cladefs cell records 0", "1 /cells/base", ""] {
            host_fs::write(dir.join(ANCESTRY), format!("{first}\n1 /cells/base\n")).unwrap();
            assert_eq!(ancestry(dir), Err(Errno::EIO), "{first:?}");
        }
        host_fs::write(dir.join(ANCESTRY), format!("{}1 /cells/base\n", header())).unwrap();
        assert_eq!(ancestry(dir), Ok(vec![(1, "/cells/base".into())]));
        host_fs::create_dir(dir.join("unreadable")).unwrap();
        assert_eq!(read(dir, "unreadable", "a directory"), Err(Errno::EIO));
    }

    /// A fork inherits what is public and what its cell was forked from, its cell nearest.
    #[test]
    fn forks_inherit_their_cells_records() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        mark_public(from.path(), &[5]).unwrap();
        let older = vec![(3, PathBuf::from("/cells/grandparent"))];
        let cell = local_cell::CellId { tenant: 0, id: 6 };
        let description = local_cell::Description { block_size: 4096, capacity: 1 << 20, cell };
        let made = local_cell::create_host_with(
            to.path(),
            description,
            "memory:///cells",
            bucket_cell::cell::Kind::Disk,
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
            ("memory:///cells", bucket_cell::cell::Kind::Disk),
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
            ("memory:///cells", bucket_cell::cell::Kind::Disk),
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

    /// cladefs's records in a cell directory: what a cell was forked from, and what a hand-over
    /// says of it.
    struct Records;

    impl formats::golden::Family for Records {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            let ancestry = [(4, "/cells/parent".into()), (3, "/cells/grandparent".into())];
            let offered = HandOver {
                plan: [0x5a; 32],
                swaps: Some(u64::MAX),
                target: 0xfedc_ba99,
                digest: std::array::from_fn(|i| i as u8),
            };
            let staged = HandOver { target: 0, swaps: None, ..offered.clone() };
            vec![
                ("ancestry", ancestry_text(&ancestry).into_bytes()),
                (OFFERED, offered.text().into_bytes()),
                (STAGED, staged.text().into_bytes()),
            ]
        }

        fn written(version: u32, case: &str, bytes: &[u8]) -> std::result::Result<String, String> {
            // Version 1's readers are this build's.
            if version != 1 {
                return Err(format!("no reader of version {version}"));
            }
            Self::read_as(case, bytes)
        }

        fn read(case: &str, bytes: &[u8]) -> std::result::Result<(), String> {
            Self::read_as(case, bytes).map(drop)
        }
    }

    impl Records {
        fn read_as(case: &str, bytes: &[u8]) -> std::result::Result<String, String> {
            let text = || std::str::from_utf8(bytes).map_err(|err| err.to_string());
            match case {
                "ancestry" => parse_lines(text()?, ancestry_line).map(|r| format!("{r:#?}")),
                OFFERED | STAGED => HandOver::read(bytes)
                    .map(|said| format!("{said:#?}"))
                    .map_err(|err| format!("{err:#}")),
                _ => Err(format!("no record {case}")),
            }
        }
    }

    #[test]
    fn hand_overs_refuse_other_versions() {
        for version in [0, FORMAT.current + 1] {
            let other = format!(r#"{{"version":{version},"plan":"another build's"}}"#);
            let err = HandOver::read(other.as_bytes()).unwrap_err();
            assert!(err.downcast_ref::<formats::Refused>().is_some(), "{err:#}");
        }
    }
}
