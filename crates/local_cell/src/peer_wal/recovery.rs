// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A host taking an `Fsync::Wal` cell reads what its backup peer holds of it, before the bucket
//! has it (`docs/design/peer-wal.md`, section 5):
//! - [`preflight_peer`] finds the peer there, the one the head names, before the head is taken
//!   (rule `check_peer_before_take`).
//! - [`Takeover::recover`] fences the peer and makes the cell's write-ahead log of its records,
//!   which the opening then recovers and uploads as it does any (rule `upload_before_clear`).
//!
//! A record is checked and written as it comes, and let go of: a takeover holds a record or two in
//! memory, however far behind its bucket the cell's writer was. Its records go where their
//! segments' logs are, which are no logs yet, as they lack their headers: those are written last,
//! once everything the peer has is there and checked, each durable before the next. A takeover that
//! stops before leaves files that the cell's next recovery removes, and the peer keeps its own
//! until the bucket has it all.

use super::{MAX_RECOVERY_BYTES, PeerWalClient, PeerWalError, ReplicaRecord};
use crate::dir::{Dir, File as _};
use crate::layout::{
    EXTENTS, LOGS, OPEN_SEGMENTS, SegmentId, cell_dir, extent_path, log_path, open_segment_path,
};
use crate::raw::RawEncryption;
use crate::upload::Failure;
use crate::wal::{LOG_HEADER, LOG_RECORDS, LogHeader, LogRecord, StartFile};
use crate::{MAX_LOG_BYTES, Recovering};
use anyhow::{Context as _, Error, ensure};
use bucket_cell::keys::Ring;
use bucket_cell::layout::{CellId, WalPeer, decode_own_extent_footer};
use extent_device::ExtentId;
use extent_frame::segment::{epoch_of, writer_of};
use futures::StreamExt as _;
use std::sync::Arc;
use std::time::Duration;

/// How much of a log is written at once.
const WRITTEN_AT_ONCE: usize = 1 << 20;

/// Preflights `peer` (`PeerWalCheck`) before bumping `<C>head.epoch` (`check_peer_before_take`).
///
/// Fails with [`PeerWalError::WrongIncarnation`] if `peer` restarted or [`PeerWalError::Unavailable`]
/// if unreachable, leaving `<C>head` untouched so a still-live writer is never fenced.
pub async fn preflight_peer(
    client: &dyn PeerWalClient,
    cell: CellId,
    peer: &WalPeer,
) -> Result<(), PeerWalError> {
    let ok = client.check_peer(cell, peer).await?;
    if bucket_cell::buggify!(0.25) {
        bucket_cell::buggify::hold(Duration::from_millis(500)).await;
    }
    if ok { Ok(()) } else { Err(PeerWalError::WrongIncarnation) }
}

/// A cell taken, whose head names a backup peer still.
pub(crate) struct Takeover<'a> {
    pub client: &'a dyn PeerWalClient,
    pub cell: CellId,
    /// The epoch the cell was taken at.
    pub epoch: u64,
    pub peer: &'a WalPeer,
    pub keys: &'a Ring,
    /// The last commit the bucket has.
    pub in_bucket: Option<u64>,
}

impl Takeover<'_> {
    /// Fences the peer, and has the cell's write-ahead log hold every commit the peer does past
    /// the bucket's: the log `recovering` has, if it does already, as a live migration's target's
    /// may, with later commits that only its writer's disk had; else one made of what the peer
    /// has. With the last commit the peer holds all of, zero if none past the bucket's: one it
    /// holds a part of was answered to nobody, and nothing may wait for it.
    ///
    /// Failing, it leaves the log it found, or none, and nothing of what the peer gave.
    pub async fn recover<D: Dir>(
        &self,
        mut recovering: Recovering<D>,
    ) -> Result<(Recovering<D>, u64), Failure> {
        let mut seen = 0;
        if recovering.has_wal() {
            let local = recovering.last_commit_held();
            if local.map_or(0, epoch_of) > self.in_bucket.map_or(0, epoch_of) {
                // Always read the peer before dropping the local WAL so a transient peer outage
                // leaves the local log intact. A local WAL may supersede `self.peer` only if it
                // holds the peer's exact commit (same writer epoch AND commit sequence >= peer's),
                // or—when the peer has no commits past the bucket—belongs to `self.peer.epoch` or
                // later rather than a stale force-dropped older epoch.
                let peer_last = self.read(Restoring::<D>::new(self, None, 0)).await?;
                seen = peer_last.map_or(0, epoch_of);
                let keeps_local = match peer_last {
                    Some(commit) => recovering.holds_commits(Some(commit)),
                    None => local.is_some_and(|commit| writer_of(commit) >= self.peer.epoch),
                };
                if keeps_local {
                    return Ok((recovering, seen));
                }
            }
            host_fs::blocking_async(|| recovering.drop_wal()).await?;
        }
        // Those of a takeover that a crash stopped, which the peer may never give again.
        host_fs::blocking_async(|| recovering.drop_unlogged_extents()).await?;
        let made = match self.read(Restoring::new(self, Some(recovering.dir()), seen)).await {
            Ok(last) => {
                let last_seq = last.map_or(0, epoch_of);
                let reloaded =
                    host_fs::blocking_async(|| self.reload(&mut recovering, last_seq)).await;
                reloaded.map(|()| last_seq).map_err(Failure::from)
            }
            Err(failure) => Err(failure),
        };
        if made.is_err() {
            // Nothing here would upload what it left of a log, nor let go of it.
            let removed = host_fs::blocking_async(|| {
                recovering.reload_wal()?;
                recovering.drop_wal()?;
                recovering.drop_unlogged_extents()
            });
            // The takeover fails for its own reason; the cell's next removes what is left.
            if let Err(err) = removed.await {
                log::warn!("cladefs: removing what a takeover of cell {} left: {err:#}", self.cell);
            }
        }
        made.map(|last| (recovering, last))
    }

    /// Has `recovering` hold the log made of what the peer has, up to its commit `last`: refused,
    /// if it doesn't, as recovery cuts a log short of a commit that something before it lacks.
    fn reload<D: Dir>(&self, recovering: &mut Recovering<D>, last: u64) -> Result<(), Error> {
        recovering.reload_wal()?;
        let held = recovering.last_commit_held().map_or(0, epoch_of);
        ensure!(
            held >= last,
            "the backup peer's log of cell {} breaks off at commit {held}, before its last, {last}",
            self.cell
        );
        Ok(())
    }

    /// Fences the peer and gives `restoring` each record it holds: the full tagged ID of the last
    /// complete commit of theirs past the bucket's, if any.
    async fn read<D: Dir>(&self, mut restoring: Restoring<'_, D>) -> Result<Option<u64>, Failure> {
        let Self { client, cell, epoch, peer, .. } = *self;
        let refused = |err: PeerWalError| {
            log::warn!("cladefs: reading cell {cell} off its backup peer {}: {err}", peer.addr);
            Failure::from(err.refusing_take(cell, peer))
        };
        fail::fail_point!("peer_wal::fence");
        let mut records = client.fence_and_read(cell, epoch, peer).await.map_err(refused)?;
        while let Some(record) = records.next().await {
            let record = record.map_err(refused)?;
            host_fs::blocking_async(|| restoring.take(record)).await?;
            if bucket_cell::buggify!(0.02) {
                bucket_cell::buggify::hold(Duration::from_millis(500)).await;
            }
        }
        Ok(host_fs::blocking_async(|| restoring.finish()).await?)
    }
}

/// A cell's write-ahead log being made of its backup peer's records, which come in the order of
/// the log; or those records checked alone, if it has no directory to go to.
struct Restoring<'a, D: Dir> {
    cell: CellId,
    keys: &'a Ring,
    in_bucket: Option<u64>,
    dir: Option<&'a D>,
    /// The segment whose records are coming.
    segment: Option<Segment<D::File>>,
    /// The segments kept, whose logs lack their headers yet: the header of each.
    kept: Vec<(u64, [u8; LOG_HEADER])>,
    own_extents: u64,
    /// The full tagged commit ID of the last commit of theirs they hold all of, if any.
    last: Option<u64>,
    /// The last the peer was found to hold all of before, which it must again.
    seen: u64,
    /// The bytes that came of segments that can't be read, which nothing says are the cell's.
    unread: u64,
}

/// A segment whose records are coming.
struct Segment<F> {
    id: SegmentId,
    /// The last commit its records are of, or of a part of.
    through: u64,
    /// Its log as far as it came, or why it can't be read. One can't be of which the peer has the
    /// end alone, having been attached in the midst of it: the bucket has it then.
    log: Result<Log<F>, Error>,
}

/// A segment's log, authentic as far as it came.
struct Log<F> {
    header: [u8; LOG_HEADER],
    salt: u64,
    encryption: Arc<RawEncryption>,
    /// Where its next record goes.
    end: u64,
    /// The first commit of its records, or of a part of it, and the last they hold all of.
    first: Option<u64>,
    last: Option<u64>,
    files: Option<Files<F>>,
}

/// What is written of a segment.
struct Files<F> {
    log: F,
    /// The bytes of its log yet to be written, and where they go.
    pending: Vec<u8>,
    at: u64,
    own_extents: Vec<ExtentId>,
}

impl<'a, D: Dir> Restoring<'a, D> {
    fn new(takeover: &Takeover<'a>, dir: Option<&'a D>, seen: u64) -> Self {
        let Takeover { cell, keys, in_bucket, .. } = *takeover;
        let (segment, kept) = (None, Vec::new());
        let (own_extents, last, unread) = (0, None, 0);
        Self { cell, keys, in_bucket, dir, segment, kept, own_extents, last, seen, unread }
    }

    fn bucket_epoch(&self) -> u64 {
        self.in_bucket.map_or(0, epoch_of)
    }

    /// Takes the peer's next record: refused if it isn't the cell's, unless the bucket has it.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn take(&mut self, record: ReplicaRecord) -> Result<(), Error> {
        record.check_bounds()?;
        let id = SegmentId { cell: self.cell.id, number: record.segment };
        if self.segment.as_ref().is_none_or(|segment| segment.id != id) {
            if let Some(before) = self.segment.take() {
                ensure!(before.id < id, "the backup peer has {id:?} after {:?}", before.id);
                self.end(before)?;
            }
            let log = Log::starting(id, &record, self.keys);
            self.segment = Some(Segment { id, through: 0, log });
        } else if !record.log_header.is_empty()
            && let Some(segment) = &mut self.segment
        {
            segment.unreadable(self.dir, anyhow::anyhow!("{id:?}'s log has another header"))?;
        }
        let Some(segment) = &mut self.segment else { return Ok(()) };
        segment.through = segment.through.max(record.commit_seq);
        if let Ok(log) = &mut segment.log {
            match log.check(id, &record, self.keys) {
                Ok(through) => {
                    segment.through = segment.through.max(through);
                    if let Some(dir) = self.dir {
                        log.write(dir, id, &record)?;
                    }
                }
                Err(why) => segment.unreadable(self.dir, why)?,
            }
        }
        if segment.log.is_err() {
            if segment.through > self.in_bucket.map_or(0, epoch_of) {
                return self.end_current();
            }
            // Bounds what a peer gets a taker to read, as each record that can be is one its
            // writer made, once.
            self.unread = self.unread.saturating_add(record.payload_bytes());
            ensure!(
                self.unread <= MAX_RECOVERY_BYTES,
                "the backup peer sent {} bytes of commits the bucket has, none authentic",
                self.unread
            );
        }
        Ok(())
    }

    fn end_current(&mut self) -> Result<(), Error> {
        match self.segment.take() {
            Some(segment) => self.end(segment),
            None => Ok(()),
        }
    }

    /// Keeps `segment`, all of whose records came, unless the bucket has it: refused, if it can't
    /// be read, or a commit between its own and those before it is missing.
    fn end(&mut self, segment: Segment<D::File>) -> Result<(), Error> {
        let Segment { id, through, log } = segment;
        let in_bucket = self.bucket_epoch();
        if through <= in_bucket {
            // Its writer had yet to tell the peer that the bucket has it.
            if let (Some(dir), Ok(Log { files: Some(files), .. })) = (self.dir, log) {
                files.remove(dir, id)?;
            }
            return Ok(());
        }
        let log = log.with_context(|| format!("reading {id:?} off the backup peer"))?;
        if let Some(first) = log.first {
            let before = self.last.map_or(0, epoch_of).max(in_bucket);
            ensure!(
                first <= before.saturating_add(1),
                "peer WAL gap for cell {}: the bucket has commits up to {in_bucket}, and the peer \
                 none between {before} and {first}",
                self.cell
            );
        }
        if let Some(commit) = log.last
            && epoch_of(commit) >= self.last.map_or(0, epoch_of)
        {
            self.last = Some(commit);
        }
        self.kept.push((id.number, log.header));
        if let Some(mut files) = log.files {
            self.own_extents += files.own_extents.len() as u64;
            files.write_pending()?;
        }
        Ok(())
    }

    /// Has the cell's write-ahead log be what came, every record having come: the full tagged ID
    /// of the last commit it holds all of, if any.
    fn finish(mut self) -> Result<Option<u64>, Error> {
        self.end_current()?;
        let last_seq = self.last.map_or(0, epoch_of);
        ensure!(
            last_seq >= self.seen,
            "the backup peer has commits of cell {} up to {last_seq}, and had them up to {}",
            self.cell,
            self.seen
        );
        let (Some(dir), false) = (self.dir, self.kept.is_empty()) else { return Ok(self.last) };
        bucket_cell::buggify::probe("peer_wal.recovery_staged");
        bucket_cell::buggify::probe_max("peer_wal.recovery_segments", self.kept.len() as u64);
        bucket_cell::buggify::probe_max("peer_wal.recovery_own_extents", self.own_extents);
        bucket_cell::buggify::sometimes(
            "peer_wal.recovery_with_own_extents",
            self.own_extents != 0,
        );
        for kind in [EXTENTS, OPEN_SEGMENTS, LOGS] {
            dir.sync_dir(&cell_dir(kind, self.cell.id))?;
        }
        dir.barrier()?;
        // The log goes on from the bucket's last commit.
        StartFile::read(dir)?.0.write(dir, self.in_bucket)?;
        // In order, each durable with its records before the next: a crash leaves the first commits
        // of the log.
        for (number, header) in &self.kept {
            let path = log_path(SegmentId { cell: self.cell.id, number: *number });
            let log = dir.open(&path, false).with_context(|| format!("opening {path}"))?;
            log.write_at(header, 0)?;
            log.sync()?;
            dir.barrier()?;
        }
        Ok(self.last)
    }
}

impl<F: crate::File> Segment<F> {
    /// It can't be read, for `why`: what is written of it goes.
    fn unreadable<D: Dir<File = F>>(&mut self, dir: Option<&D>, why: Error) -> Result<(), Error> {
        let log = std::mem::replace(&mut self.log, Err(why));
        if let (Some(dir), Ok(Log { files: Some(files), .. })) = (dir, log) {
            files.remove(dir, self.id)?;
        }
        Ok(())
    }
}

impl<F: crate::File> Log<F> {
    /// The log of `segment` that starts with `record`, which has its header, under `keys`.
    fn starting(segment: SegmentId, record: &ReplicaRecord, keys: &Ring) -> Result<Self, Error> {
        let bytes = &record.log_header;
        let (&header, _) = bytes
            .split_first_chunk()
            .with_context(|| format!("the backup peer lacks the start of {segment:?}'s log"))?;
        let read = LogHeader::of(bytes, segment)
            .with_context(|| format!("{segment:?}'s log's header is corrupt"))?;
        let encryption = read.encryption(segment, keys)?;
        let (end, salt) = (LOG_RECORDS, read.salt);
        Ok(Self { header, salt, encryption, end, first: None, last: None, files: None })
    }

    /// Checks that `record` is the next of the log, `segment`'s, and has the extents of their own
    /// it names, authentic under `keys`: the last commit it is of, or of a part of.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn check(
        &mut self,
        segment: SegmentId,
        record: &ReplicaRecord,
        keys: &Ring,
    ) -> Result<u64, Error> {
        let bytes = &record.framed_record;
        let encryption = Some(&*self.encryption);
        let (records, whole) =
            LogRecord::decode_from(bytes, self.end, self.salt, segment, encryption)?;
        ensure!(whole == bytes.len(), "{segment:?}'s log: its record at {} is torn", self.end);
        let end = self.end.checked_add(whole as u64).filter(|&end| end <= MAX_LOG_BYTES);
        self.end = end.with_context(|| format!("{segment:?}'s log is past {MAX_LOG_BYTES}"))?;

        let mut through = 0;
        for LogRecord { contents, .. } in &records {
            let part = contents.continued.as_ref().map(|part| &part.commit);
            let commits = || contents.commits.iter().chain(part).copied().map(epoch_of);
            self.first = self.first.or(commits().next());
            self.last = contents.commits.last().copied().or(self.last);
            through = commits().last().unwrap_or(0).max(through);
        }
        let named = records.iter().flat_map(|record| &record.contents.own).copied();
        let own = record.own_extents.iter().map(|(sequence, bytes)| {
            let extent = ExtentId { cell: segment.cell, sequence: *sequence };
            let len = own_extent_len(extent, bytes, keys)
                .with_context(|| format!("the backup peer's {extent:?}"))?;
            Ok::<_, Error>((extent.sequence, len))
        });
        ensure!(
            named.eq(own.collect::<Result<Vec<_>, _>>()?),
            "{segment:?}'s log: a record came without the extents it names, or with others"
        );
        Ok(through)
    }

    /// Writes `record`, checked, its extents durably.
    fn write<D: Dir<File = F>>(
        &mut self,
        dir: &D,
        segment: SegmentId,
        record: &ReplicaRecord,
    ) -> Result<(), Error> {
        let files = match &mut self.files {
            Some(files) => files,
            None => {
                // Empty: its log's records hold what goes in it.
                create(dir, &open_segment_path(segment), true)?;
                let log = create(dir, &log_path(segment), false)?;
                let (pending, own_extents) = (Vec::new(), Vec::new());
                self.files.insert(Files { log, pending, at: LOG_RECORDS, own_extents })
            }
        };
        for (sequence, bytes) in &record.own_extents {
            let extent = ExtentId { cell: segment.cell, sequence: *sequence };
            let file = create(dir, &extent_path(extent), true)?;
            files.own_extents.push(extent);
            file.write_at(bytes, 0)?;
            file.sync()?;
        }
        files.pending.extend_from_slice(&record.framed_record);
        if files.pending.len() >= WRITTEN_AT_ONCE { files.write_pending() } else { Ok(()) }
    }
}

impl<F: crate::File> Files<F> {
    fn write_pending(&mut self) -> Result<(), Error> {
        self.log.write_at(&self.pending, self.at)?;
        self.at += self.pending.len() as u64;
        self.pending = Vec::new();
        Ok(())
    }

    /// Removes the files, those of `segment`.
    fn remove<D: Dir<File = F>>(self, dir: &D, segment: SegmentId) -> Result<(), Error> {
        let own = self.own_extents.into_iter().map(extent_path);
        for path in own.chain([log_path(segment), open_segment_path(segment)]) {
            dir.remove(&path).with_context(|| format!("removing {path}"))?;
        }
        Ok(())
    }
}

/// The length of the data of `extent`, which `bytes` are the object of, whole and authentic under
/// `keys`: refused, if they are another's.
fn own_extent_len(extent: ExtentId, bytes: &[u8], keys: &Ring) -> Result<u64, Error> {
    let keys = &keys.of(extent.cell);
    let named = decode_own_extent_footer(extent_frame::footer(bytes, keys)?)?;
    ensure!(named == extent, "its object is {named:?}'s");
    Ok(extent_frame::check_under(bytes, keys)?)
}

/// The file at `path`, new: one there before is of a takeover that stopped.
fn create<D: Dir>(dir: &D, path: &str, data: bool) -> Result<D::File, Error> {
    match dir.remove(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
        _ => Ok(dir.create(path, data)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemDir;
    use crate::layout::create_cell_dirs;
    use crate::wal::{Runs, framed, log_header};
    use bucket_cell::testing::encrypting;
    use extent_frame::Salt;
    use extent_frame::segment::{Contents, tag};
    use std::ops::RangeInclusive;

    const CELL: CellId = CellId { tenant: 3, id: 7 };

    /// The bucket has commits up to this one.
    const IN_BUCKET: u64 = 2;

    /// What the peer holds past those, in segments of three commits.
    const HELD: RangeInclusive<u64> = 3..=11;

    const BLOCK: u64 = 4096;

    /// The data of the extent of its own of `commit`.
    fn own_data(commit: u64) -> Vec<u8> {
        vec![commit as u8; 3 * BLOCK as usize]
    }

    fn own_extent(extent: ExtentId, data: &[u8]) -> Vec<u8> {
        bucket_cell::layout::own_extent(extent, data, encrypting(CELL))
    }

    /// Segment `number` of `writer_epoch` as its writer's backup peer holds it, of `commits`:
    /// each a block of an extent in the segment, and, if odd, an extent of its own.
    fn segment_epoch(
        writer_epoch: u64,
        number: u64,
        commits: impl IntoIterator<Item = u64>,
    ) -> Vec<ReplicaRecord> {
        let (dek, key) = encrypting(CELL);
        let encryption = RawEncryption::of(dek, key, Salt([number as u8; extent_keys::SALT_LEN]));
        let (id, salt) = (SegmentId { cell: CELL.id, number }, 0x5a1d ^ number);
        let mut log_header = log_header(salt, id, &encryption);
        let mut end = log_header.len() as u64;
        let mut records = Vec::new();
        for (at, commit) in commits.into_iter().enumerate() {
            let (extent, own) = (2 * commit, 2 * commit + 1);
            let extents = vec![(ExtentId::new(CELL.id, extent), at as u64 * BLOCK, BLOCK)];
            let own = if commit % 2 == 1 { vec![(own, 3 * BLOCK)] } else { Vec::new() };
            let contents = Contents {
                commits: vec![tag(writer_epoch, commit)],
                next_sequence: 2 * commit + 2,
                extents,
                own: own.clone(),
                ..Contents::default()
            };
            let runs = Runs::Held(crate::wal::Bytes(vec![commit as u8; BLOCK as usize]));
            let framed_record = framed(&LogRecord { contents, runs }, end, salt, &encryption);
            end += framed_record.len() as u64;
            records.push(ReplicaRecord {
                commit_seq: commit,
                segment: number,
                log_header: std::mem::take(&mut log_header),
                framed_record,
                own_extents: own
                    .iter()
                    .map(|&(own, _)| {
                        (own, own_extent(ExtentId::new(CELL.id, own), &own_data(commit)))
                    })
                    .collect(),
                completes_commit: true,
            });
        }
        records
    }

    fn segment(number: u64, commits: impl IntoIterator<Item = u64>) -> Vec<ReplicaRecord> {
        segment_epoch(1, number, commits)
    }

    fn held() -> Vec<ReplicaRecord> {
        let commits: Vec<u64> = HELD.collect();
        let segments = commits.chunks(3).zip(5..);
        segments.flat_map(|(commits, number)| segment(number, commits.iter().copied())).collect()
    }

    /// The cell's directory, on the disk whole.
    fn directory() -> MemDir {
        let dir = MemDir::serial();
        create_cell_dirs(&dir, CELL.id).unwrap();
        for kind in crate::layout::KINDS {
            dir.sync_dir(&cell_dir(kind, CELL.id)).unwrap();
        }
        dir.barrier().unwrap();
        dir
    }

    fn restoring<'a>(dir: &'a MemDir, keys: &'a Ring) -> Restoring<'a, MemDir> {
        Restoring {
            cell: CELL,
            keys,
            in_bucket: Some(tag(1, IN_BUCKET)),
            dir: Some(dir),
            segment: None,
            kept: Vec::new(),
            own_extents: 0,
            last: None,
            seen: 0,
            unread: 0,
        }
    }

    fn restore(
        dir: &MemDir,
        records: impl IntoIterator<Item = ReplicaRecord>,
    ) -> Result<u64, Error> {
        let keys = bucket_cell::testing::ring([CELL]);
        let mut restoring = restoring(dir, &keys);
        records.into_iter().try_for_each(|record| restoring.take(record))?;
        restoring.finish().map(|last| last.map_or(0, epoch_of))
    }

    /// The commits the cell's write-ahead log in `dir` holds, all of whose extents are there.
    fn recovered(dir: &MemDir) -> Vec<u64> {
        let recovered = crate::wal::recover(dir, CELL, None).unwrap();
        let ring = bucket_cell::testing::ring([CELL]);
        for (footer, _) in &recovered.segments {
            for extent in footer.own_extents() {
                let file = dir.open(&extent_path(extent), true).unwrap();
                let mut bytes = vec![0; file.size().unwrap() as usize];
                file.read_at(&mut bytes, 0).unwrap();
                let data = extent_frame::data(&bytes, &ring.of(CELL.id)).unwrap();
                assert!(data == own_data(extent.sequence / 2), "{extent:?} is another's");
            }
        }
        // Not its footers', which name each segment's last alone.
        let records = recovered.closing.values().flatten();
        records.flat_map(|record| &record.commits).copied().map(epoch_of).collect()
    }

    /// The host loses power after any of a takeover's writes: the cell's log has none of what the
    /// peer holds until the takeover has it all, and then its first commits, whole.
    #[test]
    fn a_takeover_cut_short_by_a_crash_leaves_no_commit_or_the_first_ones() {
        let keys = bucket_cell::testing::ring([CELL]);
        let (mut partly, mut operations) = (false, 0);
        loop {
            let dir = directory();
            dir.fail_after(Some(operations));
            let mut restoring = restoring(&dir, &keys);
            let taken = held().into_iter().try_for_each(|record| restoring.take(record));
            let all_taken = taken.is_ok();
            let done = taken.and_then(|()| restoring.finish());
            for seed in 0..16 {
                let found = recovered(&dir.crash(seed));
                let case = format!("{operations} operations, seed {seed}: {found:?}");
                assert!(HELD.zip(&found).all(|(held, &found)| held == found), "{case}");
                assert!(all_taken || found.is_empty(), "{case}");
                assert!(done.is_err() || found.len() == HELD.count(), "{case}");
                partly |= !found.is_empty() && found.len() < HELD.count();
            }
            if done.is_ok() {
                break;
            }
            operations += 1;
        }
        assert!(partly, "no crash came between the first segment's header and the last's");
    }

    /// A peer gives what its writer never sent it so: the taker refuses, its cell's log as it was.
    #[test]
    fn what_a_peer_gives_is_the_writers_log_or_refused() {
        type Tamper = fn(&mut Vec<ReplicaRecord>);
        let tampers: &[(&str, Tamper)] = &[
            ("the first segment missing", |held| drop(held.drain(..3))),
            ("a segment missing", |held| drop(held.drain(3..6))),
            ("a segment without its header", |held| held[3].log_header.clear()),
            ("a segment without its first record", |held| drop(held.remove(3))),
            ("a header of another segment", |held| held[3].log_header = held[0].log_header.clone()),
            ("a corrupt header", |held| held[3].log_header[20] ^= 1),
            ("a second header", |held| held[4].log_header = held[3].log_header.clone()),
            ("a record missing", |held| drop(held.remove(4))),
            ("a record twice", |held| held.insert(4, held[4].clone())),
            ("records in another order", |held| held.swap(4, 5)),
            ("segments in another order", |held| held.rotate_left(3)),
            ("a segment twice", |held| held.extend_from_within(..3)),
            ("a flipped bit", |held| *held[4].framed_record.last_mut().unwrap() ^= 1),
            ("a torn record", |held| held[4].framed_record.truncate(100)),
            ("bytes after a record", |held| held[4].framed_record.push(0)),
            ("an extent missing", |held| held[4].own_extents.clear()),
            ("an extent of another number", |held| held[4].own_extents[0].0 += 1),
            ("an extent no commit names", |held| held[5].own_extents = held[4].own_extents.clone()),
            ("a corrupt extent", |held| *held[4].own_extents[0].1.last_mut().unwrap() ^= 1),
            ("a corrupt extent's data", |held| held[4].own_extents[0].1[0] ^= 1),
            ("another's extent", |held| {
                held[4].own_extents[0].1 = held[2].own_extents[0].1.clone();
            }),
            ("a shorter extent", |held| {
                let own = &mut held[4].own_extents[0];
                own.1 = own_extent(ExtentId::new(CELL.id, own.0), &[7; BLOCK as usize]);
            }),
            ("no extent at all", |held| held[4].own_extents[0].1.clear()),
        ];
        for (what, tamper) in tampers {
            let mut records = held();
            tamper(&mut records);
            let dir = directory();
            assert!(restore(&dir, records).is_err(), "{what}: taken");
            assert!(recovered(&dir).is_empty(), "{what}");
            // Asked again, the peer gives what it should.
            assert_eq!(restore(&dir, held()).unwrap(), *HELD.end(), "{what}");
            assert!(recovered(&dir).into_iter().eq(HELD), "{what}");
        }
    }

    /// A peer has segments that the bucket has too, its writer not having told it yet; and the end
    /// alone of one it was attached in the midst of. They are passed over, however little can be
    /// read of them, but not without end.
    #[test]
    fn segments_the_bucket_has_are_passed_over_up_to_a_point() {
        let mut in_bucket = segment(3, [1, 2]);
        in_bucket.remove(0);
        in_bucket.extend(segment(4, [1, 2]));
        in_bucket.last_mut().unwrap().framed_record.push(0);
        let dir = directory();
        let records = in_bucket.iter().cloned().chain(held());
        assert_eq!(restore(&dir, records).unwrap(), *HELD.end());
        assert!(recovered(&dir).into_iter().eq(HELD));
        let dir = directory();
        assert_eq!(restore(&dir, segment(4, [1, 2])).unwrap(), 0);
        assert!(recovered(&dir).is_empty());
        assert!(dir.files().is_empty(), "{:?}", dir.files());

        // Nor does the peer's word have the bucket's a commit that isn't.
        let mut said = held();
        said.iter_mut().for_each(|record| record.commit_seq = 1);
        assert_eq!(restore(&directory(), said).unwrap(), *HELD.end());

        let mut unread = in_bucket.swap_remove(0);
        unread.framed_record = vec![0; 32 << 20];
        let mut given = 0;
        let endless = std::iter::repeat_with(|| {
            given += 1;
            unread.clone()
        });
        assert!(restore(&directory(), endless.take(100)).is_err());
        assert_eq!(given, MAX_RECOVERY_BYTES / (32 << 20) + 1);
    }

    /// A stale local WAL from an older writer epoch (e.g. left on a previous owner after
    /// `force_drop_wal`) must never shadow a newer epoch's Peer WAL just because its bare commit
    /// sequence number is higher (ci-d20afa1e `madsim_distributed_swarm`).
    #[test]
    fn takeover_drops_stale_epoch_local_wal_with_higher_commit_seq() {
        use crate::peer_wal::{PeerWalStream, ReplicaRecords};
        use crate::{Description, LocalCell};
        use futures::future::BoxFuture;

        struct StaticPeer(Vec<ReplicaRecord>);
        impl PeerWalClient for StaticPeer {
            fn recovery_limit(&self) -> u64 {
                MAX_RECOVERY_BYTES
            }
            fn pick_peer(&self, _: &[String]) -> Option<String> {
                None
            }
            fn check_peer(
                &self,
                _: CellId,
                _: &WalPeer,
            ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
                Box::pin(async { Ok(true) })
            }
            fn fence_and_read(
                &self,
                _: CellId,
                _: u64,
                _: &WalPeer,
            ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
                let items: Vec<_> = self.0.iter().cloned().map(Ok).collect();
                Box::pin(async move { Ok(futures::stream::iter(items).boxed()) })
            }
            fn open_stream(
                &self,
                _: CellId,
                _: u64,
                _: u64,
                _: &str,
            ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
                Box::pin(async { Err(PeerWalError::Unavailable("unused".into())) })
            }
            fn drop_replica(
                &self,
                _: CellId,
                _: &WalPeer,
            ) -> BoxFuture<'static, Result<(), PeerWalError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let keys = bucket_cell::testing::ring([CELL]);
        let dir = MemDir::serial();
        LocalCell::make(
            &dir,
            Description { cell: CELL, capacity: 1 << 20, block_size: BLOCK as u32 },
            None,
            None,
        )
        .unwrap();

        // Populate `dir` with a stale epoch-2 local WAL at commit sequences 1..=5 (`in_bucket = None`).
        let mut stale = Restoring {
            cell: CELL,
            keys: &keys,
            in_bucket: None,
            dir: Some(&dir),
            segment: None,
            kept: Vec::new(),
            own_extents: 0,
            last: None,
            seen: 0,
            unread: 0,
        };
        for rec in segment_epoch(2, 1, 1..=5) {
            stale.take(rec).unwrap();
        }
        assert_eq!(stale.finish().unwrap(), Some(tag(2, 5)));

        let recovering = LocalCell::recover_unmade(dir).unwrap();
        assert_eq!(recovering.last_commit_held(), Some(tag(2, 5)));

        // The backup peer holds epoch 3's commit 1 (lower sequence number 1 < 5, newer epoch 3 > 2).
        let peer_records = segment_epoch(3, 2, [1]);
        let client = StaticPeer(peer_records);
        let peer = WalPeer {
            epoch: 3,
            incarnation: bucket_cell::layout::WalId::Boot(42),
            addr: "10.0.0.1:7001".to_owned(),
        };
        let takeover = Takeover {
            client: &client,
            cell: CELL,
            epoch: 4,
            peer: &peer,
            keys: &keys,
            in_bucket: None,
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (recovered_cell, seen) = rt.block_on(takeover.recover(recovering)).unwrap();
        assert_eq!(seen, 1);
        assert_eq!(
            recovered_cell.last_commit_held(),
            Some(tag(3, 1)),
            "Takeover::recover must drop stale epoch-2 WAL and restore epoch-3 Peer WAL"
        );
    }
}
