// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Startup checks for the retired host-shared ring, while both volume locks are held.

use anyhow::{Context as _, Error, bail, ensure};
use host_fs::aio;
use std::io;
use std::path::{Path, PathBuf};

/// Scans legacy `seg-*.wal` files in `legacy_dir` before upgrading `wal.sb` -> `volume.sb` so an
/// upgrade never silently abandons acknowledged ring-only commits. Fails hard if any legacy
/// segment matching `wal_id` still contains valid non-`Reset` commit frames or cannot be verified.
pub(super) async fn ensure_legacy_ring_drained(
    legacy_dir: &Path,
    wal_id: [u8; 16],
    expected_segment_bytes: u64,
) -> Result<(), Error> {
    use crate::posix_wal::format::{
        BATCH_HEADER_LEN, BatchHeader, ChunkKind, MAX_BATCH_FRAME_BYTES, SECTOR_SIZE as WAL_SECTOR,
        SEGMENT_MAGIC, SegmentHeader, parse_segment_filename, scan_batch_frame_meta,
    };

    let mut entries = match aio::read_dir(legacy_dir).await {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(
                Error::new(err).context(format!("reading legacy WAL {}", legacy_dir.display()))
            );
        }
    };
    let mut segments: Vec<(u64, PathBuf)> = Vec::new();
    while let Some(entry) =
        entries.next_entry().await.with_context(|| format!("iterating {}", legacy_dir.display()))?
    {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        let Some(seq) = parse_segment_filename(name_str) else { continue };
        let path = entry.path();
        let meta = aio::symlink_metadata(&path)
            .await
            .with_context(|| format!("stating legacy WAL segment {}", path.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "refusing non-regular legacy WAL segment {}",
            path.display()
        );
        segments.push((seq, path));
    }
    segments.sort_by_key(|(seq, _)| *seq);

    for (file_seq, path) in segments {
        let file = aio::File::open(&path)
            .await
            .with_context(|| format!("opening legacy WAL segment {}", path.display()))?;
        let file_len = file
            .metadata()
            .await
            .with_context(|| format!("stating legacy WAL segment {}", path.display()))?
            .len();
        // Legacy PosixWal preallocates every published `seg-*.wal` to `superblock.segment_bytes`
        // and syncs its sector-0 header before publishing: refuse zero-length, truncated, or
        // mismatched-size files as unverifiable (C1).
        ensure!(
            file_len == expected_segment_bytes && file_len >= WAL_SECTOR as u64,
            "legacy WAL segment {} has unexpected size {file_len} (expected \
             {expected_segment_bytes}); refuse to abandon unverifiable legacy WAL state",
            path.display(),
        );
        let mut sec0 = [0u8; WAL_SECTOR];
        file.read_exact_at(&mut sec0, 0)
            .await
            .with_context(|| format!("reading header of {}", path.display()))?;
        ensure!(
            sec0.get(0..8) == Some(&SEGMENT_MAGIC),
            "legacy WAL segment {} has unexpected or zeroed header magic; refuse to abandon \
             unverifiable legacy WAL state",
            path.display(),
        );
        let header = SegmentHeader::decode(&sec0)
            .with_context(|| format!("decoding legacy WAL segment header {}", path.display()))?;
        ensure!(
            header.wal_id == wal_id
                && header.segment_seq == file_seq
                && header.segment_bytes == expected_segment_bytes,
            "legacy WAL segment {} header mismatch (wal_id/seq/size); refuse to abandon \
             unverifiable legacy WAL state",
            path.display(),
        );
        let scan_end = expected_segment_bytes;
        let mut offset = WAL_SECTOR as u64;
        let mut clean_tail_stop = false;
        while offset.saturating_add(BATCH_HEADER_LEN as u64) <= scan_end {
            let mut bh_bytes = [0u8; BATCH_HEADER_LEN];
            file.read_exact_at(&mut bh_bytes, offset).await.with_context(|| {
                format!("reading batch header in {} at {offset}", path.display())
            })?;
            // Clean unused tail of a preallocated legacy segment must be all-zero through
            // `scan_end`: verify the entire remainder rather than stopping at one zeroed header,
            // so a zeroed sector followed by intact current-generation commits is refused (C1).
            if bh_bytes.iter().all(|&b| b == 0) {
                let mut check_off = offset;
                let mut buf = vec![0u8; 64 << 10];
                while check_off < scan_end {
                    let take = usize::try_from((scan_end - check_off).min(buf.len() as u64))
                        .context("legacy tail chunk length")?;
                    file.read_exact_at(&mut buf[..take], check_off).await.with_context(|| {
                        format!("verifying zeroed tail in {} at {check_off}", path.display())
                    })?;
                    ensure!(
                        buf[..take].iter().all(|&b| b == 0),
                        "legacy WAL segment {} has non-zero bytes past zeroed header at {offset} \
                         (found near {check_off}); refuse to abandon unverifiable legacy WAL state",
                        path.display(),
                    );
                    check_off = check_off.saturating_add(take as u64);
                }
                clean_tail_stop = true;
                break;
            }
            let bh = BatchHeader::decode(&bh_bytes).with_context(|| {
                format!(
                    "malformed or unverifiable batch header in legacy WAL segment {} at {offset}; \
                     refusing to abandon legacy WAL state",
                    path.display(),
                )
            })?;
            if bh.wal_id != wal_id || bh.segment_seq != file_seq {
                // Stale recycled tail from an earlier generation: only accept if the magic/CRC
                // decoded cleanly AND its segment_seq is strictly older than this segment;
                // otherwise refuse unverifiable state.
                ensure!(
                    bh.wal_id == wal_id && bh.segment_seq < file_seq,
                    "unexpected batch header generation in legacy WAL segment {} at {offset}",
                    path.display(),
                );
                clean_tail_stop = true;
                break;
            }
            let frame_bytes = bh.frame_bytes().with_context(|| {
                format!("invalid legacy batch frame length in {} at {offset}", path.display())
            })?;
            ensure!(
                frame_bytes <= MAX_BATCH_FRAME_BYTES
                    && offset.saturating_add(frame_bytes as u64) <= scan_end,
                "legacy batch frame in {} at {offset} exceeds segment bounds ({frame_bytes} bytes)",
                path.display(),
            );
            let mut frame = vec![0u8; frame_bytes];
            file.read_exact_at(&mut frame, offset).await.with_context(|| {
                format!("reading batch frame in {} at {offset}", path.display())
            })?;
            let (_, metas, consumed) = scan_batch_frame_meta(&frame).with_context(|| {
                format!(
                    "corrupt or unverifiable batch frame in legacy WAL segment {} at {offset}; \
                     refusing to abandon legacy WAL state",
                    path.display(),
                )
            })?;
            for meta in metas {
                if meta.kind != ChunkKind::Reset {
                    bail!(
                        "legacy POSIX WAL at {} still contains un-drained commit frames \
                         (segment {}, batch {}, cell {}); drain with the previous cladefsd \
                         release (cladefsctl sync / DrainMode::Bucket) and clear legacy seg-*.wal \
                         files before upgrading to durable cell_dir volumes",
                        legacy_dir.display(),
                        file_seq,
                        bh.batch_seq,
                        meta.cell,
                    );
                }
            }
            offset = offset.saturating_add(consumed as u64);
        }
        // Reject any truncated non-zero trailing bytes shorter than `BATCH_HEADER_LEN` (C1).
        if !clean_tail_stop && offset < scan_end {
            let rem = usize::try_from(scan_end - offset).context("legacy segment tail length")?;
            let mut tail = vec![0u8; rem];
            file.read_exact_at(&mut tail, offset).await.with_context(|| {
                format!("reading trailing bytes in {} at {offset}", path.display())
            })?;
            ensure!(
                tail.iter().all(|&b| b == 0),
                "legacy WAL segment {} has truncated non-zero trailing bytes at {offset}; \
                 refuse to abandon unverifiable legacy WAL state",
                path.display(),
            );
        }
    }
    Ok(())
}
