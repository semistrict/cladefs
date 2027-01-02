// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: whether a run's cells are encrypted (TASK-411.15, doc-16), as the guest tests run
//! encrypted only: scripts/test-e2e.sh gives every process of the run a KMS holding a KEK for every
//! tenant the cases use (`CLADEFS_KMS`, `CLADEFS_E2E_ENCRYPTED`), and this checks, holding no key,
//! what their cells left:
//!
//! - **The buckets**: every cell has a wrapped KEK (or was shredded); every live cell
//!   that wrote objects has a DEK; every framed object (segments,
//!   own extents, checkpoints, moves) says in its trailer it is encrypted or authenticated, none in
//!   the clear.
//! - **The cells' directories**: no framed file in the clear, nor one that is no frame.
//! - **Known plaintext**: no file of the directories checked, cells, buckets, part caches and all,
//!   nor object of the buckets, holds a run of [`crate::canary`]'s bytes, which the cases write
//!   into their guests' filesystems.
//!
//! The runner checks each case's directory once it passes (`runner test`, with
//! `CLADEFS_E2E_ENCRYPTED`), and test-e2e.sh the run's own bucket and part cache at its end
//! (`runner encrypted`).

use anyhow::Context as _;
use bucket_cell::Bucket as _;
use bucket_cell::layout;
use extent_frame::{Corrupt, Frame};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

/// The variable scripts/test-e2e.sh sets when the run's cells are to be encrypted, which the runner
/// checks each case's are.
pub const ENCRYPTED: &str = "CLADEFS_E2E_ENCRYPTED";

/// The tenants a run's KMS holds a KEK for ([`kms`]): the default tenant, 0, whose cells are the
/// daemon's own socket's and those the cases make in processes of their own (cladefs's `Storage`,
/// cladefsctl's `create`), and granted ones, of IDs up to 15 (fxfs-guest-migrate-tenant-dax's 1-4).
pub const TENANTS: std::ops::RangeInclusive<u64> = 0..=15;

/// Whether this process has a KMS to encrypt and open cells under (`CLADEFS_KMS`,
/// `CLADEFS_MASTER_KEY`): what the runner asks before it runs any case, refusing to start with
/// none, naming both, as every process that opens cells does (TASK-411.28;
/// `cladefs::bucket::require_kms`).
pub fn require_kms() -> anyhow::Result<()> {
    cladefs::bucket::require_kms().map_err(anyhow::Error::msg)
}

/// Makes a local KMS in `dir` (`CLADEFS_KMS=local://DIR`, extent_keys' `LocalKms`), holding a KEK
/// for each of [`TENANTS`]: those it holds already are kept.
pub fn kms(dir: &Path) -> anyhow::Result<()> {
    let kms = extent_keys::kms::LocalKms::open(dir).with_context(|| dir.display().to_string())?;
    for tenant in TENANTS {
        match kms.create(tenant) {
            Ok(()) | Err(extent_keys::kms::Error::Exists { .. }) => {}
            Err(err) => return Err(err).with_context(|| format!("tenant {tenant}'s KEK")),
        }
    }
    Ok(())
}

/// What a check found: what it looked at, and what of it is in the clear.
#[derive(Debug, Default)]
pub struct Report {
    pub cell_dirs: usize,
    pub cells: usize,
    pub objects: usize,
    pub files: usize,
    pub bytes: u64,
    /// What it found in the clear, a line each.
    pub clear: Vec<String>,
}

impl Report {
    /// What it looked at, on a line.
    pub fn summary(&self) -> String {
        let Self { cell_dirs, cells, objects, files, bytes, clear } = self;
        format!(
            "{cell_dirs} cell directories, {cells} cells, {objects} objects, {files} files \
             ({} MiB) read: {} in the clear",
            bytes >> 20,
            clear.len()
        )
    }

    /// Ok if nothing was found in the clear; the first things found otherwise.
    pub fn verdict(&self) -> anyhow::Result<()> {
        if self.clear.is_empty() {
            return Ok(());
        }
        const SHOWN: usize = 20;
        let mut said = format!("not encrypted: {}", self.summary());
        for line in self.clear.iter().take(SHOWN) {
            said += &format!("\n  {line}");
        }
        if self.clear.len() > SHOWN {
            said += &format!("\n  ... and {} more", self.clear.len() - SHOWN);
        }
        anyhow::bail!(said)
    }
}

/// Checks a case's directory `dir`: every cell directory in it, every bucket in it, and every file
/// under it for known plaintext. What its cells left in the run's own bucket is checked with that, at
/// the run's end: no cell directory says which bucket its cell is in.
pub fn case(dir: &Path) -> anyhow::Result<Report> {
    run(&[], &[dir.to_owned()])
}

/// Checks the buckets `buckets` (URLs), and every cell directory, bucket and file under `dirs`, as
/// [`case`] does: the run's own bucket and part cache.
pub fn run(buckets: &[String], dirs: &[PathBuf]) -> anyhow::Result<Report> {
    let mut report = Report::default();
    let mut buckets: BTreeSet<String> = buckets.iter().cloned().collect();
    let finder = Finder::new();
    for dir in dirs {
        walk(dir, &finder, &mut report, &mut buckets)?;
    }
    check_buckets(&buckets, &finder, &mut report)?;
    Ok(report)
}

/// Walks `dir`: every regular file searched for known plaintext; each cell directory, which has one
/// for each kind of a cell's files, checked ([`cell_dir`]); each file bucket, a directory
/// holding the local bucket's locks, put in `buckets`.
fn walk(
    dir: &Path,
    finder: &Finder,
    report: &mut Report,
    buckets: &mut BTreeSet<String>,
) -> anyhow::Result<()> {
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| dir.display().to_string()),
        };
        let mut bucket = false;
        let mut within = BTreeSet::new();
        for entry in entries {
            let entry = entry.with_context(|| dir.display().to_string())?;
            let path = entry.path();
            let kind = entry.file_type().with_context(|| path.display().to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                within.insert(name);
                dirs.push(path);
            } else if kind.is_file() {
                bucket |= name.starts_with(bucket_cell::local::LOCK);
                search_file(&path, finder, report)?;
            }
        }
        if local_cell::KINDS.iter().all(|&kind| within.contains(kind)) {
            cell_dir(&dir, report)?;
        }
        if bucket {
            buckets.insert(format!("file://{}/", dir.display()));
        }
    }
    Ok(())
}

/// Checks the cell directory `dir`: each file framed whole says in its trailer that it is encrypted.
/// Raw files say nothing of it, and are searched for known plaintext alone.
fn cell_dir(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    report.cell_dirs += 1;
    for kind in local_cell::KINDS {
        for cell in names(&dir.join(kind))? {
            for file in names(&dir.join(kind).join(&cell))? {
                let path = format!("{kind}/{cell}/{file}");
                if !local_cell::is_framed(&path) {
                    continue;
                }
                let path = dir.join(path);
                let Some(trailer) = trailer(&path).with_context(|| path.display().to_string())?
                else {
                    continue;
                };
                let frame = Frame::of_trailer(&trailer);
                check_frame(&trailer, frame, || path.display().to_string(), report);
            }
        }
    }
    Ok(())
}

/// The names in the directory `dir`, none if it is gone, as what a cell being served has may be.
fn names(dir: &Path) -> anyhow::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| dir.display().to_string()),
    };
    let named = entries.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    named.collect::<std::io::Result<_>>().with_context(|| dir.display().to_string())
}

/// The last bytes of the framed file at `path`, as many as a trailer has or all there are, or none if
/// it is gone.
fn trailer(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(extent_frame::TRAILER)))?;
    let mut trailer = Vec::new();
    file.read_to_end(&mut trailer)?;
    Ok(Some(trailer))
}

/// Checks the framed file or object at `at`, which ends in `bytes`: `frame` is what they parse as.
fn check_frame(
    bytes: &[u8],
    frame: Result<Frame, Corrupt>,
    at: impl Fn() -> String,
    report: &mut Report,
) {
    if extent_frame::in_the_clear(bytes) {
        report.clear.push(format!("{}: framed in the clear", at()));
    } else if let Err(err) = frame {
        report.clear.push(format!("{}: not a frame: {err}", at()));
    }
}

/// Checks the buckets at `urls`.
fn check_buckets(
    urls: &BTreeSet<String>,
    finder: &Finder,
    report: &mut Report,
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("a runtime for the buckets")?;
    for url in urls {
        runtime.block_on(bucket(url, finder, report))?;
    }
    Ok(())
}

/// Checks the objects of the bucket at `url`.
async fn bucket(url: &str, finder: &Finder, report: &mut Report) -> anyhow::Result<()> {
    let object_bucket =
        bucket_cell::object_bucket::ObjectBucket::from_url(url).map_err(anyhow::Error::msg)?;
    let listed = object_bucket.list("").await.with_context(|| format!("listing {url}"))?;
    let written: BTreeSet<_> = listed
        .iter()
        .filter_map(|meta| match layout::kind(&meta.key) {
            layout::Kind::Segment { cell, .. }
            | layout::Kind::Extent { cell, .. }
            | layout::Kind::Checkpoint { cell, .. } => Some(cell),
            _ => None,
        })
        .collect();
    for meta in &listed {
        let key = meta.key.as_str();
        let at = || format!("{url} {key}");
        // A refusal fails the check (board 6800).
        let got = bucket_cell::bucket::get(&object_bucket, key).await;
        let Some(object) = got.with_context(|| format!("reading {url}"))? else {
            continue; // Deleted since it was listed.
        };
        let framed = match layout::kind(key) {
            layout::Kind::Segment { .. }
            | layout::Kind::Extent { .. }
            | layout::Kind::Checkpoint { .. }
            | layout::Kind::Evidence { .. } => true,
            layout::Kind::Head { cell } => {
                report.cells += 1;
                let record = layout::Record::decode(cell, &object.bytes).with_context(at)?;
                let (keks_empty, shredded, deks_empty, deleted) = (
                    record.keks.is_empty(),
                    record.shredded,
                    record.deks.is_empty(),
                    record.deleted(),
                );
                if keks_empty && !shredded {
                    report.clear.push(format!("{}: cell {cell}: no KEK, in the clear", at()));
                }
                if deks_empty && !deleted && written.contains(&cell) {
                    report
                        .clear
                        .push(format!("{}: cell {cell} wrote objects, its head has no DEK", at()));
                }
                false
            }
            _ => false,
        };
        report.objects += 1;
        report.bytes += object.bytes.len() as u64;
        if framed {
            check_frame(&object.bytes, Frame::of(&object.bytes), at, report);
        }
        if let Some(offset) = finder.find(&object.bytes) {
            report.clear.push(format!("{}: holds known plaintext at {offset}", at()));
        }
    }
    Ok(())
}

/// Reads the file at `path` for known plaintext.
fn search_file(path: &Path, finder: &Finder, report: &mut Report) -> anyhow::Result<()> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| path.display().to_string()),
    };
    report.files += 1;
    let mut chunk = vec![0; CHUNK];
    let mut at = 0u64;
    loop {
        let read = read_full(&mut file, &mut chunk).with_context(|| path.display().to_string())?;
        if read == 0 {
            return Ok(());
        }
        report.bytes += read as u64;
        if let Some(offset) = finder.find(&chunk[..read]) {
            let offset = at + offset as u64;
            report.clear.push(format!("{}: holds known plaintext at {offset}", path.display()));
            return Ok(());
        }
        at += read as u64;
    }
}

/// Reads into `buf` until it is full or the file ends: how many bytes.
fn read_full(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        match file.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(more) => read += more,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(read)
}

/// The bytes a file is read in, a multiple of [`STRIDE`].
const CHUNK: usize = 4 << 20;

/// How far apart the places are that [`Finder`] looks at: any run of the canary's bytes this long
/// and [`WORD`] more is found, wherever it is.
const STRIDE: usize = 512;

/// The bytes [`Finder`] looks up at each place, then as many after them to be sure.
const WORD: usize = 8;

/// Finds runs of [`crate::canary`]'s bytes in other bytes, at any offset: every [`WORD`] bytes of
/// the canary, at each of its offsets, by their value, and the canary's bytes; a place
/// [`STRIDE`] bytes apart looked up, and the [`WORD`] after it compared. A run of
/// `STRIDE + 2 * WORD` bytes or more has one of those places in it. The canary is random: a word
/// found by chance in other bytes is one in 2^44 a place, and two in a row none.
struct Finder {
    words: HashMap<u64, u32>,
    canary: &'static [u8],
}

impl Finder {
    fn new() -> Self {
        let canary = crate::canary::bytes();
        let mut words = HashMap::with_capacity(canary.len());
        for offset in 0..=canary.len() - WORD {
            words.entry(word(&canary[offset..])).or_insert(offset as u32);
        }
        Self { words, canary }
    }

    /// The offset in `bytes` of a run of the canary's, if they hold one.
    fn find(&self, bytes: &[u8]) -> Option<usize> {
        (0..bytes.len().saturating_sub(2 * WORD - 1)).step_by(STRIDE).find(|&at| {
            self.words.get(&word(&bytes[at..])).is_some_and(|&offset| {
                let next = offset as usize + WORD;
                self.canary.get(next..next + WORD) == Some(&bytes[at + WORD..at + 2 * WORD])
            })
        })
    }
}

/// The first [`WORD`] bytes of `bytes`, as a number.
fn word(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..WORD].try_into().expect("a word's bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bucket_cell::layout::CellId;

    /// Runs of the canary are found at any offset, in any bytes, once long enough; other bytes,
    /// and runs too short, are not.
    #[test]
    fn known_plaintext_is_found_wherever_it_is() {
        let finder = Finder::new();
        let canary = crate::canary::bytes();
        let noise = crate::canary::stream(3 * STRIDE).iter().map(|byte| !byte).collect::<Vec<_>>();
        assert_eq!(finder.find(&noise), None);
        for (at, from, len) in [(0, 0, 2 * WORD), (5, 77, STRIDE + 2 * WORD), (1000, 4096, 4096)] {
            let mut bytes = noise.clone();
            bytes.splice(at..at, canary[from..from + len].iter().copied());
            let found = finder.find(&bytes);
            assert!(
                found.is_some_and(|found| (at..at + len).contains(&found)),
                "{at} {from} {len}"
            );
        }
        // Shorter than a stride and two words, between places: not found.
        let mut bytes = noise.clone();
        bytes.splice(1..1, canary[..STRIDE].iter().copied());
        assert_eq!(finder.find(&bytes), None);
    }

    /// A directory of files: one holding a run of the canary at an odd offset is named, with its
    /// offset; the others, and a cell-less directory, find nothing.
    #[test]
    fn files_holding_known_plaintext_are_named() {
        let dir = tempfile::Builder::new().prefix("encrypted").tempdir().unwrap();
        let clean: Vec<u8> = crate::canary::stream(10_000).iter().map(|byte| !byte).collect();
        std::fs::write(dir.path().join("clean"), clean).unwrap();
        let mut held = vec![0u8; CHUNK - 3];
        held.extend_from_slice(&crate::canary::bytes()[4096..8192]);
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/held"), &held).unwrap();
        let report = case(dir.path()).unwrap();
        assert_eq!((report.cell_dirs, report.files), (0, 2));
        let held = dir.path().join("sub/held");
        // Found at the first place in it, the second chunk's first byte.
        assert_eq!(report.clear, [format!("{}: holds known plaintext at {CHUNK}", held.display())]);
        assert!(report.verdict().is_err());
    }

    /// Of a cell directory, the files framed whole are checked by their trailers: not those still
    /// being framed, nor raw ones.
    #[test]
    fn a_cells_framed_files_are_checked() {
        let dir = tempfile::Builder::new().prefix("encrypted-cell").tempdir().unwrap();
        let secret = extent_keys::Secret::from_bytes(&[5; extent_keys::KEY_LEN]);
        let key = extent_keys::KeyId { cell: 1, generation: 1 };
        let whole = extent_frame::Packer::new((&secret, key)).finish(b"footer");
        let mut clear = whole.clone();
        let kind = clear.len() - extent_frame::TRAILER as usize + 28;
        clear[kind] = 0;
        assert!(extent_frame::in_the_clear(&clear));
        // As `base32_id::Padded` names the files of numbers below 10.
        let name = |number: u64| format!("{number:013}");
        let cell = dir.path().join("cell");
        for kind in local_cell::KINDS {
            let of = cell.join(kind).join(name(1));
            std::fs::create_dir_all(&of).unwrap();
            std::fs::write(of.join(name(1)), &whole).unwrap();
            std::fs::write(of.join(name(2)), &clear).unwrap();
            std::fs::write(of.join(name(3)), b"no frame").unwrap();
            std::fs::write(of.join(format!("framing-{}", name(4))), b"no frame yet").unwrap();
        }
        let report = case(dir.path()).unwrap();
        assert_eq!(report.cell_dirs, 1);
        let mut found = report.clear.clone();
        found.sort();
        let at = |kind: &str, number| cell.join(kind).join(name(1)).join(name(number));
        let (in_the_clear, no_frame) = ("framed in the clear", "not a frame");
        let meant = ["extents", "segments"].into_iter().flat_map(|kind| {
            [(2, in_the_clear), (3, no_frame)]
                .map(|(number, why)| format!("{}: {why}", at(kind, number).display()))
        });
        let meant: Vec<String> = meant.collect();
        assert_eq!(found.len(), meant.len(), "{found:?}");
        for (found, meant) in found.iter().zip(&meant) {
            assert!(found.starts_with(meant), "{found}, not {meant}");
        }
        assert!(report.verdict().is_err());
    }

    /// Board 16723: `head` objects hold `layout::Record`, which must decode and have its KEK/DEK
    /// invariants checked.
    #[test]
    fn bucket_checks_head_records() {
        let dir = tempfile::Builder::new().prefix("encrypted-bucket").tempdir().unwrap();
        let url = format!("file://{}/", dir.path().display());
        let put = |key: &str, bytes: &[u8]| {
            let path = dir.path().join(key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };

        let kek =
            bucket_cell::keys::Kek { generation: 1, wrapped: extent_keys::Wrapped(vec![1; 40]) };
        let dek = bucket_cell::keys::Dek {
            generation: 1,
            kek: 1,
            wrapped: extent_keys::Wrapped(vec![2; 40]),
        };
        let secret = extent_keys::Secret::from_bytes(&[7; extent_keys::KEY_LEN]);
        let encrypted_seg = |cell: CellId| {
            let id = extent_keys::KeyId { cell: cell.id, generation: 1 };
            extent_frame::Packer::new((&secret, id)).finish(b"footer")
        };

        // 1. Encrypted cell with KEK, DEK, and encrypted per-epoch segment -> clean.
        let cell_ok = CellId { tenant: 0, id: 1 };
        let head_ok = layout::Head {
            format: layout::FORMAT.current,
            epoch: 1,
            opened: Some(1),
            keks: vec![kek.clone()],
            deks: vec![dek],
            ..layout::Head::default()
        };
        put(&layout::head(cell_ok), &layout::Record::of(&head_ok).encode().unwrap());
        put(&layout::segment(cell_ok, 0, 1), &encrypted_seg(cell_ok));

        let report = run(std::slice::from_ref(&url), &[]).unwrap();
        assert_eq!(report.cells, 1);
        assert!(report.clear.is_empty(), "unexpected clear findings: {:?}", report.clear);
        report.verdict().unwrap();

        // 2. Cell with no KEK (not shredded) -> flagged.
        let cell_no_kek = CellId { tenant: 0, id: 3 };
        let head_no_kek = layout::Head {
            format: layout::FORMAT.current,
            epoch: 1,
            opened: Some(1),
            ..layout::Head::default()
        };
        put(&layout::head(cell_no_kek), &layout::Record::of(&head_no_kek).encode().unwrap());

        // 3. Cell with KEK, no DEK, and a written per-epoch segment -> flagged.
        let cell_no_dek = CellId { tenant: 0, id: 4 };
        let head_no_dek = layout::Head {
            format: layout::FORMAT.current,
            epoch: 1,
            opened: Some(1),
            keks: vec![kek],
            ..layout::Head::default()
        };
        put(&layout::head(cell_no_dek), &layout::Record::of(&head_no_dek).encode().unwrap());
        put(&layout::segment(cell_no_dek, 0, 1), &encrypted_seg(cell_no_dek));

        let report = run(std::slice::from_ref(&url), &[]).unwrap();
        assert_eq!(report.cells, 3);
        assert_eq!(report.clear.len(), 2, "clear findings: {:?}", report.clear);
        assert!(report.clear.iter().any(|l| l.contains("no KEK, in the clear")));
        assert!(report.clear.iter().any(|l| l.contains("wrote objects, its head has no DEK")));
        assert!(report.verdict().is_err());
    }

    /// Board 16733: `Kind::Evidence` objects use `layout::with_footer` and must be checked as
    /// framed objects so cleartext or malformed evidence recordings cannot escape the encryption
    /// audit.
    #[test]
    fn bucket_checks_evidence_frames_are_encrypted() {
        let dir = tempfile::Builder::new().prefix("encrypted-evidence").tempdir().unwrap();
        let url = format!("file://{}/", dir.path().display());
        let put = |key: &str, bytes: &[u8]| {
            let path = dir.path().join(key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };

        let cell = CellId { tenant: 0, id: 10 };
        let secret = extent_keys::Secret::from_bytes(&[9; extent_keys::KEY_LEN]);
        let key_id = extent_keys::KeyId { cell: cell.id, generation: 1 };
        let units = vec![bucket_cell::evidence::Unit {
            extent: cladefs::ExtentId::new(cell.id, 1),
            mib: 0,
            first: 0,
        }];

        // 1. Encrypted evidence frame -> clean.
        let ok_key = layout::evidence(cell, 1, 0, 1);
        let ok_bytes = bucket_cell::evidence::encode_as(
            &ok_key,
            &units,
            (&secret, key_id),
            layout::FORMAT.current,
        );
        put(&ok_key, &ok_bytes);

        let report = run(std::slice::from_ref(&url), &[]).unwrap();
        assert!(report.clear.is_empty(), "unexpected clear findings: {:?}", report.clear);
        report.verdict().unwrap();

        // 2. Cleartext evidence frame (trailer encryption kind zeroed) -> flagged as framed in the
        //    clear.
        let clear_key = layout::evidence(cell, 1, 0, 2);
        let mut clear_bytes = bucket_cell::evidence::encode_as(
            &clear_key,
            &units,
            (&secret, key_id),
            layout::FORMAT.current,
        );
        let enc_offset = clear_bytes.len() - extent_frame::TRAILER as usize + 28;
        clear_bytes[enc_offset] = 0;
        assert!(extent_frame::in_the_clear(&clear_bytes));
        put(&clear_key, &clear_bytes);

        // 3. Unframed / malformed evidence object -> flagged as not a frame.
        let raw_key = layout::evidence(cell, 1, 0, 3);
        put(&raw_key, b"not-an-extent-frame");

        let report = run(std::slice::from_ref(&url), &[]).unwrap();
        assert_eq!(report.clear.len(), 2, "clear findings: {:?}", report.clear);
        assert!(
            report
                .clear
                .iter()
                .any(|l| l.contains(&clear_key) && l.contains("framed in the clear")),
            "expected cleartext evidence finding, got {:?}",
            report.clear
        );
        assert!(
            report.clear.iter().any(|l| l.contains(&raw_key) && l.contains("not a frame")),
            "expected unframed evidence finding, got {:?}",
            report.clear
        );
        assert!(report.verdict().is_err());
    }
}
