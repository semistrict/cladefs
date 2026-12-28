// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: host boot identity for ephemeral cells (`[disk].ephemeral_journal`).
//!
//! Ephemeral cell ownership and live migration are fenced in the bucket via
//! `<C>head` (`Record::ephemeral_owner`), naming this daemon's unified odd non-zero per-boot ID
//! (`crate::Host::boot_id`). Ephemeral cells do not survive a daemon crash-restart: every boot
//! mints a fresh `boot_id` in memory rather than reusing a persisted incarnation across restarts.
//!
//! [`FORMAT`] (`"ephemeral host"`, v2) and [`decode`] stay frozen so pre-existing on-disk files
//! remain readable by diagnostics (`cladefs-cluster-audit`) and golden-corpus tests.

use anyhow::{Context as _, Error};
use host_fs::aio;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The host's ephemeral identity bound to this boot's unified `boot_id`.
pub struct Host {
    incarnation: u64,
}

/// Per-host state holding whether ephemeral cells (`[disk].ephemeral_journal`) are enabled on
/// this host (board 10962).
pub struct State {
    host: Mutex<Option<Arc<Host>>>,
}

impl State {
    pub fn new() -> Self {
        Self { host: Mutex::new(None) }
    }
}

/// The frozen family of ephemeral host files (doc-28), whose first line is [`HEADER`] and the
/// version. Kept readable for diagnostics and golden-corpus checks; new boots use
/// `crate::Host::boot_id()` directly instead of persisting an incarnation across restarts.
pub const FORMAT: formats::Format = formats::Format::new("ephemeral host", 2, 2);

/// What each file's first line says before its version.
const HEADER: &str = "cladefs ephemeral host ";

/// The error of a file whose first line names no version of [`FORMAT`]: refused (a version named,
/// but not read, is [`formats::Refused`]).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a file of no ephemeral host format, its first line {found:?}: refused")]
pub struct Format {
    /// Its first line, its first 64 characters.
    pub found: String,
}

/// Enables ephemeral cells at `dir` on `host_ctx`, binding them to `host_ctx.boot_id()`.
///
/// Any legacy persisted `incarnation` or staged `incarnation.new*` files left in `dir` by an older
/// build are removed so stale incarnations are never reused across crash-restarts.
pub async fn open_on(host_ctx: &crate::Host, dir: &Path) -> Result<Arc<Host>, Error> {
    aio::create_dir_all_durably(dir).await.with_context(|| format!("making {}", dir.display()))?;
    let mut root_dir = aio::read_dir(dir).await?;
    while let Some(found) = root_dir.next_entry().await? {
        let entry_path = found.path();
        if (entry_path.file_name().and_then(|n| n.to_str()) == Some(INCARNATION)
            || is_staged_incarnation(&entry_path))
            && let Err(err) = aio::remove_file(&entry_path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err.into());
        }
    }
    let incarnation = host_ctx.boot_id();
    let host = Arc::new(Host { incarnation });
    *host_ctx.ephemeral.host.lock().unwrap() = Some(host.clone());
    log::info!("{}", opened(dir, incarnation));
    Ok(host)
}

/// Enables ephemeral cells on the process-default host context.
#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub async fn open(dir: &Path) -> Result<Arc<Host>, Error> {
    open_on(crate::Host::process(), dir).await
}

/// What the daemon logs as it opens the host's ephemeral directory at `dir` of `incarnation`.
pub fn opened(dir: &Path, incarnation: u64) -> String {
    format!("cladefsd: ephemeral cells at {}, boot_id {}", dir.display(), said(incarnation))
}

/// A boot ID printed in base 32 (board 8521, hotbed question 480).
pub fn said(incarnation: u64) -> base32_id::Short {
    base32_id::Short(incarnation)
}

/// `host_ctx`'s opened ephemeral identity, or `ENOTSUP` if `[disk].ephemeral_journal` is not set.
pub fn host_on(host_ctx: &crate::Host) -> Result<Arc<Host>, crate::Errno> {
    host_ctx.ephemeral.host.lock().unwrap().clone().ok_or(crate::Errno::ENOTSUP)
}

/// Returns this host process's unified odd non-zero boot ID (`host_ctx.boot_id()`).
pub fn incarnation_on(host_ctx: &crate::Host) -> u64 {
    host_ctx.boot_id()
}

impl Host {
    /// Its boot ID, which its ephemeral cells' heads name.
    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }
}

const INCARNATION: &str = "incarnation";

/// Encodes `value` with the frozen [`FORMAT`] header line followed by JSON.
pub fn encode(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    let mut bytes = format!("{HEADER}{}\n", FORMAT.current).into_bytes();
    serde_json::to_writer(&mut bytes, value)?;
    Ok(bytes)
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

/// Decodes a frozen [`FORMAT`] record from untrusted bytes.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    let mut lines = bytes.splitn(2, |&byte| byte == b'\n');
    let found = lines.next().unwrap_or_default();
    let version = parse_header_version(found)?;
    let json = lines.next().unwrap_or_default();
    FORMAT.check(version)?;
    Ok(serde_json::from_slice(json)?)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The family's golden corpus (doc-28): each kind of file, as every version wrote it, read by
    /// this build.
    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<Files>(env!("CARGO_MANIFEST_DIR"));
    }

    struct Files;

    impl formats::golden::Family for Files {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            let incarnation = encode(&0xfedc_ba98_7654_3211_u64).expect("encoding a corpus's file");
            vec![("incarnation", incarnation)]
        }

        fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
            if version != 2 || !bytes.starts_with(format!("{HEADER}{version}\n").as_bytes()) {
                return Err(format!("not a file of version {version}"));
            }
            Self::read_as(case, bytes)
        }

        fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
            Self::read_as(case, bytes).map(drop)
        }
    }

    impl Files {
        fn read_as(case: &str, bytes: &[u8]) -> Result<String, String> {
            match case {
                "incarnation" => decode::<u64>(bytes)
                    .map(|value| format!("{value:#?}"))
                    .map_err(|err| format!("{err:#}")),
                _ => Err(format!("no file {case}")),
            }
        }
    }

    #[tokio::test]
    async fn hosts_use_fresh_boot_id_and_decode_refuses_other_versions() {
        let dir = tempfile::tempdir().unwrap();
        let host_a = crate::Host::new();
        let host_b = crate::Host::new();
        let stale_inc = dir.path().join("incarnation.new.0000000000000003");
        let legacy_inc = dir.path().join(INCARNATION);
        aio::write(&stale_inc, b"stale").await.unwrap();
        aio::write(&legacy_inc, &encode(&12345u64).unwrap()).await.unwrap();

        let inc_a = open_on(&host_a, dir.path()).await.unwrap().incarnation();
        assert_eq!(inc_a, host_a.boot_id());
        assert_ne!(inc_a, 0);
        assert_eq!(inc_a & 1, 1);
        assert!(!aio::exists(&stale_inc).await.unwrap());
        assert!(!aio::exists(&legacy_inc).await.unwrap());

        // A restarted host (new `Host`) gets a fresh boot ID and never reuses the prior one.
        let inc_b = open_on(&host_b, dir.path()).await.unwrap().incarnation();
        assert_eq!(inc_b, host_b.boot_id());
        assert_ne!(inc_b, inc_a);

        for bad in [
            format!("{HEADER}{}\n1\n", FORMAT.oldest - 1),
            format!("{HEADER}{}\n1\n", FORMAT.current + 1),
        ] {
            let err = decode::<u64>(bad.as_bytes()).unwrap_err();
            assert!(err.downcast_ref::<formats::Refused>().is_some(), "{err:#}");
        }
    }
}
