// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A host taking an `Fsync::Wal` cell makes the commits again that its backup peer holds and the
//! bucket doesn't yet (`docs/design/peer-wal.md`, section 5):
//! - [`preflight_peer`] finds the peer there, the one the head names, before the head is taken
//!   (rule `check_peer_before_take`).
//! - [`Takeover::open`] fences the peer, opens the cell from the bucket, and makes each commit the
//!   peer gives again in it: the cell is nobody's until it has them all, and then uploads them as
//!   it does any (rule `upload_before_clear`).
//!
//! A record is checked as it comes ([`Checker`]), made part of a commit, and let go of: a takeover
//! holds a record or two in memory, however far behind its bucket the cell's writer was. The peer
//! keeps its own until the bucket has it all, so that a takeover that stops before leaves nothing
//! that matters, and this host, or another, makes it anew.

use super::record::{Bytes, LOG_RECORDS, LogHeader, LogRecord, Runs};
use super::{MAX_RECOVERY_BYTES, PeerWalClient, PeerWalError, ReplicaRecord, ReplicaRecords};
use crate::cell::takeover::Replay;
use crate::dir::Dir;
use crate::layout::SegmentId;
use crate::raw::{RawEncryption, SECTOR};
use crate::upload::Failure;
use crate::{LocalCell, MAX_LOG_BYTES, MAX_RAW_SEGMENT_BYTES, Opening, Options, Recovering};
use anyhow::{Context as _, Error, bail, ensure};
use bucket_cell::keys::Ring;
use bucket_cell::layout::{CellId, WalPeer, decode_own_extent_footer};
use extent_device::ExtentId;
use extent_frame::Parts;
use extent_frame::segment::{Contents, epoch_of, writer_of};
use futures::StreamExt as _;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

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
}

impl Takeover<'_> {
    /// Fences the peer, which takes no more of the cell from its writer, and opens `recovering`, the
    /// cell, as `opening` says the bucket holds it, with every commit past the bucket's that the
    /// peer holds all of. One it holds a part of was answered to nobody, and is dropped.
    ///
    /// The peer alone says what the cell has past the bucket's end, whatever this host has of it
    /// ([`crate::Index`]), which may be of commits the cell moved on without. Failing, the takeover
    /// leaves nothing of the peer's that a later opening here goes by.
    pub async fn open<D: Dir>(
        &self,
        recovering: Recovering<D>,
        options: Options,
        opening: Opening,
    ) -> Result<LocalCell<D>, Failure> {
        let Self { client, cell, epoch, peer, .. } = *self;
        let fenced = client.fence_and_read(cell, epoch, peer).await;
        let records = fenced.map_err(|err| self.refused(err))?;
        let recovering = recovering.without_index();
        let open = host_fs::blocking_async(|| recovering.open(options, opening)).await?;
        if let Err(failure) = self.apply(records, &open).await {
            // Here, awaited: dropped, it would close holding the thread.
            open.discard().await;
            return Err(failure);
        }
        Ok(open)
    }

    /// Makes the commits of `records`, the peer's, again in `open`, the cell as the bucket has it,
    /// past the last it has. Cut short, it leaves `open` with some of them, and good for nothing but
    /// to be closed, which leaves none of them here.
    async fn apply<D: Dir>(
        &self,
        mut records: ReplicaRecords,
        open: &LocalCell<D>,
    ) -> Result<(), Failure> {
        let mut checker = Checker::new(self, open.last_commit()?);
        let mut replay = open.replay(self.peer.epoch);
        while let Some(record) = records.next().await {
            let record = record.map_err(|err| self.refused(err))?;
            if let Some(part) = host_fs::blocking_async(|| checker.take(record)).await? {
                part.make(&mut replay).await?;
            }
            if bucket_cell::buggify!(0.02) {
                bucket_cell::buggify::hold(Duration::from_millis(500)).await;
            }
        }
        replay.finish().await?;
        checker.report();
        Ok(())
    }

    fn refused(&self, err: PeerWalError) -> Failure {
        let Self { cell, peer, .. } = *self;
        log::warn!("cladefs: reading cell {cell} off its backup peer {}: {err}", peer.addr);
        Failure::from(err.refusing_take(cell, peer))
    }
}

/// What a backup peer gives of a cell, checked as it comes: refused, unless it is what the cell's
/// writer made, in its order, and nothing between is missing.
struct Checker<'a> {
    cell: CellId,
    keys: &'a Ring,
    /// The epoch of the writer whose commits the peer holds.
    writer: u64,
    /// The number of the last commit the bucket has.
    in_bucket: u64,
    /// The segment whose records are coming.
    segment: Option<Segment>,
    /// The number of the last commit that came whole, or that the bucket has.
    last: u64,
    /// The segment that the commit after it went on past, if a part of that one came.
    begun: Option<SegmentId>,
    /// The bytes that came of segments that can't be read, which nothing says are the cell's.
    unread: u64,
    /// How many segments and extents of their own came of commits past the bucket's.
    segments: u64,
    own_extents: u64,
}

/// A segment whose records are coming.
struct Segment {
    id: SegmentId,
    /// The last commit its records are of, or of a part of.
    through: u64,
    /// Its log as far as it came, or why it can't be read. One can't be of which the peer has the
    /// end alone, having been attached in the midst of it: the bucket has it then.
    log: Result<Log, Error>,
    /// Whether a record of it is of a commit past the bucket's.
    needed: bool,
}

/// A segment's log, authentic as far as it came.
struct Log {
    salt: u64,
    encryption: Arc<RawEncryption>,
    /// Where its next record goes.
    end: u64,
}

/// What a segment holds of a commit, all of it or a part: authentic, but for the data of extents of
/// their own, which is checked as it is read.
struct Part {
    /// The commit's tag.
    commit: u64,
    contents: Contents,
    /// The data of the runs it seals in the segment, one after another, as the segment stores it.
    held: Vec<u8>,
    runs: Vec<Run>,
    encryption: Arc<RawEncryption>,
    own: Vec<Own>,
}

/// An extent sealed in a segment.
struct Run {
    extent: ExtentId,
    /// Where it is in the segment.
    offset: u64,
    /// Where its data is in [`Part::held`].
    held: Range<usize>,
}

/// An extent stored on its own: its object, naming it.
struct Own {
    extent: ExtentId,
    parts: Parts,
    bytes: Vec<u8>,
}

impl<'a> Checker<'a> {
    /// What checks what the peer of `takeover` gives, the bucket having the cell's commits up to
    /// `in_bucket`.
    fn new(takeover: &Takeover<'a>, in_bucket: u64) -> Self {
        let Takeover { cell, keys, peer, .. } = *takeover;
        Self {
            cell,
            keys,
            writer: peer.epoch,
            in_bucket,
            segment: None,
            last: in_bucket,
            begun: None,
            unread: 0,
            segments: 0,
            own_extents: 0,
        }
    }

    /// Takes the peer's next record: what it holds of a commit, if the bucket doesn't have that.
    /// Refused if it isn't the cell's, or not the next.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn take(&mut self, record: ReplicaRecord) -> Result<Option<Part>, Error> {
        record.check_bounds()?;
        let id = SegmentId { cell: self.cell.id, number: record.segment };
        let segment = match self.segment.take() {
            Some(mut segment) if segment.id == id => {
                if !record.log_header.is_empty() {
                    segment.log = Err(anyhow::anyhow!("{id:?}'s log has another header"));
                }
                segment
            }
            before => {
                if let Some(before) = before {
                    ensure!(before.id < id, "the backup peer has {id:?} after {:?}", before.id);
                }
                let log = Log::starting(id, &record.log_header, self.keys);
                Segment { id, through: 0, log, needed: false }
            }
        };
        let segment = self.segment.insert(segment);
        segment.through = segment.through.max(record.commit_seq);
        let bytes = record.payload_bytes();
        if let Ok(log) = &mut segment.log {
            match log.next(id, record, self.keys) {
                Ok(part) => {
                    segment.through = segment.through.max(epoch_of(part.commit));
                    return self.next(id, part);
                }
                Err(why) => segment.log = Err(why),
            }
        }
        if segment.through > self.in_bucket
            && let Some(Segment { log: Err(why), .. }) = self.segment.take()
        {
            return Err(why.context(format!("reading {id:?} off the backup peer")));
        }
        // Bounds what a peer gets a taker to read, as each record that can be is one its writer
        // made, once.
        self.unread = self.unread.saturating_add(bytes);
        ensure!(
            self.unread <= MAX_RECOVERY_BYTES,
            "the backup peer sent {} bytes of commits the bucket has, none authentic",
            self.unread
        );
        Ok(None)
    }

    /// `part`, which `segment` holds, unless the bucket has its commit: refused, if that isn't the
    /// writer's whose peer it is, or a commit, or a part of this one, is missing before it.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn next(&mut self, segment: SegmentId, part: Part) -> Result<Option<Part>, Error> {
        let (cell, in_bucket, last) = (self.cell, self.in_bucket, self.last);
        let (writer, commit) = (writer_of(part.commit), epoch_of(part.commit));
        if commit <= in_bucket {
            // Its writer had yet to tell the peer so.
            return Ok(None);
        }
        ensure!(
            writer == self.writer,
            "the backup peer of cell {cell}'s writer of epoch {} has a commit of epoch {writer}'s",
            self.writer
        );
        ensure!(commit > last, "the backup peer has commit {commit} of cell {cell} after {last}");
        ensure!(
            last.checked_add(1) == Some(commit),
            "peer WAL gap for cell {cell}: the bucket has commits up to {in_bucket}, and the peer \
             none between {last} and {commit}"
        );
        if let Some(begun) = self.begun {
            // A commit goes on from each segment it fills in the next.
            ensure!(
                begun.number.checked_add(1) == Some(segment.number),
                "the backup peer lacks a part of commit {commit} of cell {cell}: {segment:?} has \
                 one after {begun:?}"
            );
        }
        match part.contents.continued {
            Some(_) => self.begun = Some(segment),
            None => (self.begun, self.last) = (None, commit),
        }
        if let Some(segment) = &mut self.segment
            && !std::mem::replace(&mut segment.needed, true)
        {
            self.segments = self.segments.saturating_add(1);
        }
        self.own_extents = self.own_extents.saturating_add(part.own.len() as u64);
        Ok(Some(part))
    }

    /// Says what came, for the simulations to know what they reach.
    fn report(&self) {
        if self.segments == 0 {
            return;
        }
        bucket_cell::buggify::probe("peer_wal.recovery_staged");
        bucket_cell::buggify::probe_max("peer_wal.recovery_segments", self.segments);
        bucket_cell::buggify::probe_max("peer_wal.recovery_own_extents", self.own_extents);
        bucket_cell::buggify::sometimes(
            "peer_wal.recovery_with_own_extents",
            self.own_extents != 0,
        );
    }
}

impl Log {
    /// The log of `segment` that starts with `header`, under `keys`.
    fn starting(segment: SegmentId, header: &[u8], keys: &Ring) -> Result<Self, Error> {
        ensure!(!header.is_empty(), "the backup peer lacks the start of {segment:?}'s log");
        let read = LogHeader::of(header, segment)
            .with_context(|| format!("{segment:?}'s log's header is corrupt"))?;
        let encryption = read.encryption(segment, keys)?;
        Ok(Self { salt: read.salt, encryption, end: LOG_RECORDS })
    }

    /// What `record`, the next of the log, `segment`'s, holds of a commit, with the extents of
    /// their own it names, whose objects are under `keys`.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn next(
        &mut self,
        segment: SegmentId,
        record: ReplicaRecord,
        keys: &Ring,
    ) -> Result<Part, Error> {
        let bytes = &record.framed_record;
        let (records, whole) =
            LogRecord::decode_from(bytes, self.end, self.salt, segment, &self.encryption)?;
        ensure!(whole == bytes.len(), "{segment:?}'s log: its record at {} is torn", self.end);
        let end = self.end.checked_add(whole as u64).filter(|&end| end <= MAX_LOG_BYTES);
        self.end = end.with_context(|| format!("{segment:?}'s log is past {MAX_LOG_BYTES}"))?;
        let Ok([LogRecord { mut contents, runs }]) = <[LogRecord; 1]>::try_from(records) else {
            bail!("{segment:?}'s log: not one record came as one");
        };
        let commit = commit_of(&mut contents)
            .with_context(|| format!("{segment:?}'s log: a record of no one commit"))?;
        let Runs::Held(Bytes(held)) = runs else {
            bail!("{segment:?}'s log: a record came without the data of its commit's runs");
        };
        let runs = Run::all(&contents, held.len())
            .with_context(|| format!("{segment:?}'s log: a record whose runs are not its data"))?;

        let named = contents.own.iter().map(|&(sequence, _)| sequence);
        ensure!(
            named.eq(record.own_extents.iter().map(|&(sequence, _)| sequence)),
            "{segment:?}'s log: a record came without the extents it names, or with others"
        );
        let own =
            contents.own.iter().zip(record.own_extents).map(|(&(_, len), (sequence, bytes))| {
                let extent = ExtentId { cell: segment.cell, sequence };
                Own::of(extent, len, bytes, keys)
                    .with_context(|| format!("the backup peer's {extent:?}"))
            });
        let own = own.collect::<Result<_, _>>()?;
        Ok(Part { commit, contents, held, runs, encryption: self.encryption.clone(), own })
    }
}

/// The tag of the one commit that `contents`, a record's, are of: all of it, or the end, or the
/// runs of a part, which the segments after go on with, and nothing else.
fn commit_of(contents: &mut Contents) -> Option<u64> {
    match contents.continued.take() {
        None => match contents.commits[..] {
            [commit] => Some(commit),
            _ => None,
        },
        Some(part) if *contents == Contents::default() => {
            Some(contents.continued.insert(part).commit)
        }
        Some(_) => None,
    }
}

impl Run {
    /// The runs `contents` name, whose data is `held` bytes, one after another: refused if they
    /// aren't those of whole sectors of a segment.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn all(contents: &Contents, held: usize) -> Result<Vec<Self>, Error> {
        let mut at = 0usize;
        let runs = contents.runs().map(|&(extent, offset, len)| {
            let end = offset.checked_add(len).filter(|&end| end <= MAX_RAW_SEGMENT_BYTES);
            ensure!(
                end.is_some() && offset.is_multiple_of(SECTOR) && len.is_multiple_of(SECTOR),
                "{extent:?}, of {len} bytes at {offset}, is no run of a segment's sectors"
            );
            let held = range_of(at as u64, usize::try_from(len)?)?;
            at = held.end;
            Ok(Self { extent, offset, held })
        });
        let runs = runs.collect::<Result<_, Error>>()?;
        ensure!(at == held, "runs of {at} bytes, with {held} bytes of data");
        Ok(runs)
    }

    /// Fills `buf` with what the extent holds at `from`, which `part`, whose run it is, has.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn read(&self, part: &Part, from: u64, buf: &mut [u8]) -> Result<(), Error> {
        let range = range_of(from, buf.len())?;
        let bytes = part.held.get(self.held.clone()).and_then(|run| run.get(range));
        let bytes = bytes.with_context(|| format!("{:?} is read past its end", self.extent))?;
        buf.copy_from_slice(bytes);
        part.encryption.decrypt(self.offset.saturating_add(from), buf);
        Ok(())
    }
}

impl Own {
    /// `extent`, of `len` bytes, whose object is `bytes`, under `keys`: refused, if that is
    /// another's.
    fn of(extent: ExtentId, len: u64, bytes: Vec<u8>, keys: &Ring) -> Result<Self, Error> {
        let keys = &keys.of(extent.cell);
        let named = decode_own_extent_footer(extent_frame::footer(&bytes, keys)?)?;
        ensure!(named == extent, "its object is {named:?}'s");
        let parts = Parts::of(&bytes, keys)?;
        let held = parts.frame.data_len;
        ensure!(held == len, "its object is of {held} bytes, and its commit's of {len}");
        Ok(Self { extent, parts, bytes })
    }

    /// Fills `buf` with what the extent holds at `from`, checking the parts of its object that it
    /// reads.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn read(&self, from: u64, buf: &mut [u8]) -> Result<(), Error> {
        let end = from.saturating_add(buf.len() as u64);
        let data = self.parts.read(from..end, |stored| {
            let range = usize::try_from(stored.start)?..usize::try_from(stored.end)?;
            let stored = self.bytes.get(range).context("its object is cut short")?;
            Ok::<_, Error>(stored.to_vec())
        });
        let data = data.with_context(|| format!("the backup peer's {:?}", self.extent))?;
        ensure!(data.len() == buf.len(), "{:?} is read past its end", self.extent);
        buf.copy_from_slice(&data);
        Ok(())
    }
}

/// The `len` bytes at `from`: refused, if there can't be so many.
fn range_of(from: u64, len: usize) -> Result<Range<usize>, Error> {
    let from = usize::try_from(from)?;
    let end = from.checked_add(len).with_context(|| format!("{len} bytes at {from}"))?;
    Ok(from..end)
}

impl Part {
    /// Has the cell of `replay` write what the commit wrote, and make the commit, if this is the end
    /// of it.
    async fn make<D: Dir>(self, replay: &mut Replay<'_, D>) -> Result<(), Error> {
        for run in &self.runs {
            let len = run.held.len() as u64;
            replay.extent(run.extent, len, |from, buf| run.read(&self, from, buf)).await?;
        }
        for own in &self.own {
            let len = own.parts.frame.data_len;
            replay.extent(own.extent, len, |from, buf| own.read(from, buf)).await?;
        }
        if self.contents.continued.is_some() {
            return Ok(());
        }
        // The cell's from here: what records the commit reads them back.
        drop((self.held, self.own));
        replay.commit(self.commit, &self.contents).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::segment_path;
    use crate::peer_wal::PeerWalStream;
    use crate::peer_wal::record::{framed, log_header};
    use crate::{Description, Index, MemDir, Relocating};
    use bucket_cell::State;
    use bucket_cell::layout::{Head, WalId};
    use bucket_cell::testing::encrypting;
    use extent_frame::Salt;
    use extent_frame::segment::{Chain, Footer, NewVersion, tag};
    use futures::future::BoxFuture;
    use std::collections::BTreeMap;
    use std::ops::RangeInclusive;

    const CELL: CellId = CellId { tenant: 3, id: 7 };

    /// The bucket has commits up to this one.
    const IN_BUCKET: u64 = 2;

    /// What the peer holds past those, in segments of three commits.
    const HELD: RangeInclusive<u64> = 3..=11;

    const BLOCK: u64 = 4096;

    /// The epoch of the writer lost, whose commits the peer holds.
    const LOST: u64 = 1;

    /// Small, for a commit to fill segments and seal extents in files of their own.
    const OPTIONS: Options = Options {
        max_extent: 32 * BLOCK,
        segment_size: 16 * BLOCK,
        segment_age: Duration::from_secs(3600),
        large_extent: 24 * BLOCK,
        open_files: 64,
    };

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
            let offset = at as u64 * BLOCK;
            let own = if commit % 2 == 1 { vec![(own, 3 * BLOCK)] } else { Vec::new() };
            let contents = Contents {
                commits: vec![tag(writer_epoch, commit)],
                next_sequence: 2 * commit + 2,
                extents: vec![(ExtentId::new(CELL.id, extent), offset, BLOCK)],
                own: own.clone(),
                ..Contents::default()
            };
            let mut held = vec![commit as u8; BLOCK as usize];
            encryption.encrypt(offset, &mut held);
            let runs = Runs::Held(Bytes(held));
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
        segment_epoch(LOST, number, commits)
    }

    fn held() -> Vec<ReplicaRecord> {
        let commits: Vec<u64> = HELD.collect();
        let segments = commits.chunks(3).zip(5..);
        segments.flat_map(|(commits, number)| segment(number, commits.iter().copied())).collect()
    }

    /// A backup peer that gives these, and then is lost, if `lost`.
    struct Peer {
        gives: std::sync::Mutex<Option<Box<dyn Iterator<Item = ReplicaRecord> + Send>>>,
        lost: bool,
    }

    impl Peer {
        fn giving<I>(records: I, lost: bool) -> Self
        where
            I: IntoIterator<Item = ReplicaRecord, IntoIter: Send + 'static>,
        {
            Self { gives: std::sync::Mutex::new(Some(Box::new(records.into_iter()))), lost }
        }
    }

    impl PeerWalClient for Peer {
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
            let gives = self.gives.lock().unwrap().take().expect("read once");
            let lost = self.lost.then(|| Err(PeerWalError::Unavailable("lost".into())));
            let records = futures::stream::iter(gives.map(Ok).chain(lost)).boxed();
            Box::pin(async move { Ok(records) })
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

    /// The cell as the bucket has it, and how many segments of it.
    #[derive(Clone)]
    struct Bucket {
        state: State,
        segments: u64,
    }

    impl Bucket {
        /// One that has commits up to `commit` of a cell, and no extent of theirs.
        fn at(commit: u64) -> Self {
            let mut state = State::new(CELL);
            state.last_commit = (commit > 0).then(|| tag(LOST, commit));
            state.next_sequence = 2 * commit + 2;
            state.capacity = Some(1 << 20);
            Self { state, segments: 4 }
        }

        /// What the writer that takes the cell at `epoch` opens it with.
        fn opening(&self, epoch: u64) -> Opening {
            let chain = Chain::new(CELL, epoch, self.segments, self.state.next_sequence);
            let head = Head { epoch, ..Head::default() };
            let taken = bucket_cell::TakenCell::of(head, &self.state, chain);
            let keys = bucket_cell::testing::ring([CELL]);
            let (state, taken) = (self.state.clone(), Some(taken));
            Opening { state, layer: None, taken, cache: None, keys, held: None }
        }

        /// The bucket once it has what the cell in `dir` closed with too.
        fn with_closed(&self, dir: &MemDir) -> Self {
            let Self { mut state, mut segments } = self.clone();
            for footer in closed(dir) {
                state.apply_contents(segments, 9, &footer.contents);
                segments += 1;
            }
            Self { state, segments }
        }
    }

    /// The footers of the segments that the cell in `dir` closed with.
    fn closed(dir: &MemDir) -> Vec<Footer> {
        let index = dir.index().expect("it closed with what its bucket lacks");
        let Index::Kept(index) = &*index else { panic!("{index:?}") };
        let files: BTreeMap<_, _> = dir.files().into_iter().collect();
        let keys = bucket_cell::testing::ring([CELL]).of(CELL.id);
        let footer = |&number: &u64| {
            let framed = &files[&segment_path(SegmentId { cell: CELL.id, number })];
            let footer = extent_frame::footer(framed, &keys).unwrap();
            crate::segments::segment_footer(footer).unwrap().expect("a segment's has a footer")
        };
        index.segments.iter().map(footer).collect()
    }

    /// The description of the cells these tests open.
    const DESCRIPTION: Description =
        Description { cell: CELL, capacity: 1 << 20, block_size: BLOCK as u32 };

    /// A host's directory of the cell.
    fn directory() -> MemDir {
        let dir = MemDir::serial();
        LocalCell::make(&dir, DESCRIPTION).unwrap();
        dir
    }

    /// The host of `dir` takes the cell that `bucket` has from its writer of epoch `lost`, whose
    /// backup peer is `peer`.
    async fn take_over(
        dir: &MemDir,
        bucket: &Bucket,
        lost: u64,
        peer: Peer,
    ) -> Result<LocalCell<MemDir>, Failure> {
        let keys = bucket_cell::testing::ring([CELL]);
        let named =
            WalPeer { epoch: lost, incarnation: WalId::Boot(42), addr: "10.0.0.1:7001".to_owned() };
        let takeover =
            Takeover { client: &peer, cell: CELL, epoch: lost + 1, peer: &named, keys: &keys };
        let recovering = LocalCell::recover(dir.clone(), DESCRIPTION)?;
        takeover.open(recovering, OPTIONS, bucket.opening(lost + 1)).await
    }

    /// As [`take_over`], off a peer that gives all of `records`, of a cell whose commits up to
    /// [`IN_BUCKET`] the bucket has.
    async fn taken(
        dir: &MemDir,
        records: impl IntoIterator<Item = ReplicaRecord, IntoIter: Send + 'static>,
    ) -> Result<LocalCell<MemDir>, Failure> {
        take_over(dir, &Bucket::at(IN_BUCKET), LOST, Peer::giving(records, false)).await
    }

    fn read(cell: &LocalCell<MemDir>, sequence: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        cell.read(ExtentId::new(CELL.id, sequence), 0, &mut data).unwrap();
        data
    }

    /// Checks that `cell` has the commits `commits` of [`segment_epoch`]'s, and no other past the
    /// bucket's.
    fn holds(cell: &LocalCell<MemDir>, commits: RangeInclusive<u64>, case: &str) {
        assert_eq!(cell.last_commit().unwrap(), *commits.end(), "{case}");
        assert_eq!(cell.info().unwrap().next_sequence, 2 * commits.end() + 2, "{case}");
        let mut bytes = 0;
        for commit in commits {
            bytes += BLOCK;
            let data = vec![commit as u8; BLOCK as usize];
            assert!(read(cell, 2 * commit, data.len()) == data, "{case}: commit {commit}");
            if commit % 2 == 1 {
                let data = own_data(commit);
                bytes += data.len() as u64;
                assert!(read(cell, 2 * commit + 1, data.len()) == data, "{case}: commit {commit}");
            }
        }
        assert_eq!(cell.info().unwrap().used, bytes, "{case}");
    }

    /// A takeover cut short after any record the peer gives, or any change its host makes to its
    /// disk, by what fails there, leaves nothing that keeps a later one on that host from finding
    /// the cell whole.
    #[tokio::test]
    async fn a_takeover_cut_short_leaves_the_cell_whole_for_a_later_one() {
        let bucket = Bucket::at(IN_BUCKET);
        for given in 0..=HELD.count() {
            let (dir, case) = (directory(), format!("{given} records"));
            let peer = Peer::giving(held().into_iter().take(given), true);
            assert!(take_over(&dir, &bucket, LOST, peer).await.is_err(), "{case}");
            assert_eq!(dir.index(), None, "{case}");
            holds(&taken(&dir, held()).await.unwrap(), HELD, &case);
        }

        let mut operations = 0;
        loop {
            let (dir, case) = (directory(), format!("{operations} operations"));
            dir.fail_after(Some(operations));
            let cut_short = taken(&dir, held()).await;
            dir.fail_after(None);
            // One open may have failed by the framing of a segment, which its opening doesn't wait for.
            if let Ok(cell) = cut_short
                && cell.last_commit().is_ok()
            {
                holds(&cell, HELD, &case);
                break;
            }
            assert_eq!(dir.index(), None, "{case}");
            holds(&taken(&dir, held()).await.unwrap(), HELD, &case);
            operations += 1;
        }
    }

    /// Dropped midway, as its caller's task is cancelled, a takeover leaves nothing either.
    #[tokio::test]
    async fn a_takeover_dropped_midway_leaves_nothing() {
        struct Stuck(Peer);
        impl PeerWalClient for Stuck {
            fn recovery_limit(&self) -> u64 {
                self.0.recovery_limit()
            }
            fn pick_peer(&self, exclude: &[String]) -> Option<String> {
                self.0.pick_peer(exclude)
            }
            fn check_peer(
                &self,
                cell: CellId,
                peer: &WalPeer,
            ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
                self.0.check_peer(cell, peer)
            }
            fn fence_and_read(
                &self,
                cell: CellId,
                epoch: u64,
                peer: &WalPeer,
            ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
                let given = self.0.fence_and_read(cell, epoch, peer);
                Box::pin(async { Ok(given.await?.chain(futures::stream::pending()).boxed()) })
            }
            fn open_stream(
                &self,
                cell: CellId,
                epoch: u64,
                base: u64,
                addr: &str,
            ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
                self.0.open_stream(cell, epoch, base, addr)
            }
            fn drop_replica(
                &self,
                cell: CellId,
                peer: &WalPeer,
            ) -> BoxFuture<'static, Result<(), PeerWalError>> {
                self.0.drop_replica(cell, peer)
            }
        }

        let (dir, bucket) = (directory(), Bucket::at(IN_BUCKET));
        let keys = bucket_cell::testing::ring([CELL]);
        let peer =
            WalPeer { epoch: LOST, incarnation: WalId::Boot(42), addr: "10.0.0.1:7001".to_owned() };
        let client = &Stuck(Peer::giving(held(), false));
        let takeover = Takeover { client, cell: CELL, epoch: 2, peer: &peer, keys: &keys };
        let recovering = LocalCell::recover(dir.clone(), DESCRIPTION).unwrap();
        let mut taking = Box::pin(takeover.open(recovering, OPTIONS, bucket.opening(2)));
        assert!(futures::poll!(taking.as_mut()).is_pending());
        assert_ne!(dir.files(), [], "none of it was made before the drop");
        drop(taking);
        assert_eq!(dir.index(), None);
        holds(&taken(&dir, held()).await.unwrap(), HELD, "after");
    }

    /// A peer gives what its writer never sent it so: the taker refuses, and keeps none of it.
    #[tokio::test]
    async fn what_a_peer_gives_is_the_writers_log_or_refused() {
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
            ("two records as one", |held| {
                let next = held.remove(4).framed_record;
                held[3].framed_record.extend(next);
            }),
            ("a segment of another writer's", |held| {
                held.truncate(6);
                held.extend(segment_epoch(LOST + 1, 7, 9..=11));
            }),
            ("a segment that starts with a commit there is", |held| {
                held.truncate(6);
                held.extend(segment(7, 8..=11));
            }),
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
            assert!(taken(&dir, records).await.is_err(), "{what}: taken");
            assert_eq!(dir.index(), None, "{what}");
            // Asked again, the peer gives what it should.
            holds(&taken(&dir, held()).await.unwrap(), HELD, what);
        }
    }

    /// A peer has segments that the bucket has too, its writer not having told it yet; and the end
    /// alone of one it was attached in the midst of. They are passed over, however little can be
    /// read of them, but not without end.
    #[tokio::test]
    async fn segments_the_bucket_has_are_passed_over_up_to_a_point() {
        let mut in_bucket = segment(3, [1, 2]);
        in_bucket.remove(0);
        in_bucket.extend(segment(4, [1, 2]));
        in_bucket.last_mut().unwrap().framed_record.push(0);
        let records = in_bucket.clone().into_iter().chain(held());
        holds(&taken(&directory(), records).await.unwrap(), HELD, "after the bucket's");
        let none = taken(&directory(), segment(4, [1, 2])).await.unwrap();
        assert_eq!(none.last_commit().unwrap(), IN_BUCKET);
        assert_eq!(none.info().unwrap().used, 0);

        // A taker before this one had the bucket take its own segments of them, ending elsewhere.
        let peer = Peer::giving(held(), false);
        let later = take_over(&directory(), &Bucket::at(4), LOST, peer).await.unwrap();
        holds(&later, 5..=*HELD.end(), "from the midst of a segment");

        // Nor does the peer's word have the bucket's a commit that isn't.
        let mut said = held();
        said.iter_mut().for_each(|record| record.commit_seq = 1);
        holds(&taken(&directory(), said).await.unwrap(), HELD, "said to be the bucket's");

        let mut unread = in_bucket.swap_remove(0);
        unread.framed_record = vec![0; 32 << 20];
        let given = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = given.clone();
        let endless = std::iter::repeat_with(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            unread.clone()
        });
        assert!(taken(&directory(), endless.take(100)).await.is_err());
        let given = given.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(given, MAX_RECOVERY_BYTES / (32 << 20) + 1);
    }

    /// What a writer of an older epoch closed with on the host (e.g. a previous owner, its Peer WAL
    /// dropped by `force_drop_wal`) must never shadow a newer epoch's Peer WAL just because its bare
    /// commit sequence number is higher (ci-d20afa1e `madsim_distributed_swarm`).
    #[tokio::test]
    async fn a_takeover_drops_what_an_older_writer_closed_with_of_a_higher_commit_seq() {
        let (dir, bucket) = closed_behind().await;

        // The backup peer holds epoch 3's commit 1 (lower sequence number 1 < 5, newer epoch 3 > 2).
        let peer = Peer::giving(segment_epoch(3, 2, [1]), false);
        let cell = take_over(&dir, &bucket, 3, peer).await.unwrap();
        holds(&cell, 1..=1, "after an older writer");
        cell.close().await.unwrap();
        assert_eq!(bucket.with_closed(&dir).state.last_commit, Some(tag(3, 1)));
    }

    /// An opening finds that the cell moved on without what this host closed it with, and drops that:
    /// cut short by what fails on its host's disk, after any change it makes there, it leaves the cell to
    /// be opened all the same.
    #[tokio::test]
    async fn an_opening_cut_short_as_it_drops_what_the_cell_moved_on_without_is_made_again() {
        for operations in 0.. {
            let ((dir, _), moved_on) = (closed_behind().await, Bucket::at(IN_BUCKET));
            let open = || {
                let recovering = LocalCell::recover(dir.clone(), DESCRIPTION)?;
                recovering.open(OPTIONS, moved_on.opening(3))
            };
            dir.fail_after(Some(operations));
            let cut_short = open();
            let failed = dir.has_failed();
            dir.fail_after(None);
            let cell = match cut_short {
                Ok(cell) => cell,
                Err(_) => open().unwrap_or_else(|err| panic!("after {operations}: {err:#}")),
            };
            assert_eq!(cell.last_commit().unwrap(), IN_BUCKET, "after {operations}");
            cell.discard().await;
            if !failed {
                assert!(operations > 0, "it changed nothing on its disk");
                return;
            }
        }
    }

    /// A host's directory of the cell that it closed with an epoch-2 writer's commits 1..=5, none of them
    /// the bucket's, which is as returned.
    async fn closed_behind() -> (MemDir, Bucket) {
        let (dir, bucket) = (directory(), Bucket { segments: 0, ..Bucket::at(0) });
        let recovering = LocalCell::recover(dir.clone(), DESCRIPTION).unwrap();
        let writer = recovering.open(OPTIONS, bucket.opening(2)).unwrap();
        for commit in 1..=5 {
            writer.write(ExtentId::new(CELL.id, commit), 0, &[2; BLOCK as usize]).await.unwrap();
            writer.commit(None).await.unwrap();
        }
        writer.close().await.unwrap();
        drop(writer);
        assert!(!closed(&dir).is_empty());
        (dir, bucket)
    }

    /// A cell's writer, and what it wrote that its cell holds, by extent.
    struct Written {
        cell: LocalCell<MemDir>,
        data: BTreeMap<u64, Vec<u8>>,
    }

    impl Written {
        async fn write(&mut self, sequence: u64, offset: u64, blocks: u64) {
            let bytes: Vec<u8> = (0..blocks * BLOCK)
                .map(|at| (sequence * 31 + offset + at / 512 + at % 251) as u8)
                .collect();
            self.cell.write(ExtentId::new(CELL.id, sequence), offset, &bytes).await.unwrap();
            let held = self.data.entry(sequence).or_default();
            let end = offset as usize + bytes.len();
            held.resize(held.len().max(end), 0);
            held[offset as usize..end].copy_from_slice(&bytes);
        }

        fn free(&mut self, sequence: u64) {
            self.cell.free(ExtentId::new(CELL.id, sequence)).unwrap();
            self.data.remove(&sequence);
        }

        async fn commit(&self) {
            let root = [self.cell.last_commit().unwrap() as u8 + 1];
            self.cell.commit(Some(&root)).await.unwrap();
        }
    }

    /// The commits of a writer lost, each of a kind of its own, after two that the bucket has: with
    /// the bucket, what the writer's peer holds, and the bucket as it would be had the writer gone
    /// on.
    async fn lost_writer() -> (Bucket, Vec<ReplicaRecord>, Bucket, Written) {
        let empty = Bucket { segments: 0, state: State::new(CELL) };
        let dir = directory();
        let cell = LocalCell::recover(dir.clone(), DESCRIPTION).unwrap();
        let cell = cell.open(OPTIONS, empty.opening(LOST - 1)).unwrap();
        let mut first = Written { cell, data: BTreeMap::new() };
        for sequence in 1..=4 {
            first.write(sequence, 0, 2).await;
            first.commit().await;
        }
        first.cell.close().await.unwrap();
        let bucket = empty.with_closed(&dir);

        let dir = directory();
        let cell = LocalCell::recover(dir.clone(), DESCRIPTION).unwrap();
        let cell = cell.open(OPTIONS, bucket.opening(LOST)).unwrap();
        cell.enable_capture();
        let mut lost = Written { cell, data: BTreeMap::new() };
        // Of an extent written over, one with a hole, and one large enough for a file of its own.
        lost.write(5, 0, 4).await;
        lost.write(5, BLOCK, 1).await;
        lost.write(6, 2 * BLOCK, 1).await;
        lost.write(7, 0, 30).await;
        lost.commit().await;
        // Of frees: of what the bucket has, of what it doesn't, and of what no commit held.
        lost.free(1);
        lost.free(5);
        lost.write(8, 0, 1).await;
        lost.free(8);
        lost.commit().await;
        // Of a relocation out of the bucket's segments.
        let extent = ExtentId::new(CELL.id, 2);
        let from = bucket.state.extents.get(&extent).unwrap().clone();
        let data = first.data[&2].clone().into();
        let moved = lost.cell.relocate(vec![Relocating { extent, from, data }]).await.unwrap();
        assert_eq!(moved.bytes, 2 * BLOCK);
        // Of a growth, with what has room in the cell for it alone.
        let capacity = (1 << 20) + (256 * BLOCK);
        let room = lost.cell.stage_capacity_growth(capacity).unwrap();
        for sequence in 10..20 {
            lost.write(sequence, 0, 28).await;
        }
        lost.cell.commit_with_capacity(Some(b"grown"), capacity).await.unwrap();
        drop(room);
        // Past the segment it starts in and the next.
        for sequence in 20..32 {
            lost.write(sequence, 0, 10).await;
        }
        lost.commit().await;
        // Of a version, and of the capacity alone, and setting no root.
        lost.cell.commit_version(NewVersion { id: 77, keep_last: Some(3) }, true).await.unwrap();
        lost.cell.set_capacity(capacity + BLOCK).await.unwrap();
        lost.write(40, 0, 1).await;
        lost.cell.commit(None).await.unwrap();

        // All that was committed so far, which is all that anyone is answered for.
        lost.cell.capture(u64::MAX).await.unwrap();
        let records = lost.cell.peer_wal_outbox().take(u64::MAX);
        let records = records.into_iter().map(|placed| (*placed.record).clone()).collect();
        lost.cell.close().await.unwrap();
        (bucket.clone(), records, bucket.with_closed(&dir), lost)
    }

    /// What a state says of its cell, but where its extents are.
    fn said(Bucket { state, .. }: &Bucket) -> impl PartialEq + std::fmt::Debug {
        let extents: Vec<_> = state.extents.iter().map(|(extent, at)| (*extent, at.len)).collect();
        let State { next_sequence, root, last_commit, spent, capacity, .. } = state.clone();
        (extents, next_sequence, root, last_commit, spent, capacity)
    }

    /// Whatever a writer's commits did, the cell is after its loss what it would have been: as its
    /// taker reads it, and as the taker's own segments have the bucket say. Each commit keeps the
    /// number and the tag its writer gave it, and the taker goes on after the last.
    #[tokio::test]
    async fn a_taker_goes_on_from_where_its_writer_was_lost() {
        let (bucket, records, went_on, lost) = lost_writer().await;
        let (numbers, last) = (records.iter().map(|record| record.commit_seq), 12);
        assert_eq!(numbers.clone().last(), Some(last));
        let spanning = records.iter().filter(|record| !record.completes_commit).count();
        assert!(spanning >= 2, "{spanning} parts of commits");
        assert_eq!(went_on.state.last_commit, Some(tag(LOST, last)));

        let dir = directory();
        let peer = Peer::giving(records, false);
        let cell = take_over(&dir, &bucket, LOST, peer).await.unwrap();
        assert!(cell.peer_wal_outbox().take(u64::MAX).is_empty(), "sent to another peer");
        assert_eq!(cell.last_commit().unwrap(), last);
        assert_eq!(cell.root().unwrap(), went_on.state.root.clone().unwrap());
        assert_eq!(Some(cell.info().unwrap().capacity), went_on.state.capacity);
        let version = NewVersion { id: 77, keep_last: Some(3) };
        assert_eq!(cell.local_versions(0), [(10, version)]);
        for (&sequence, data) in &lost.data {
            assert!(read(&cell, sequence, data.len()) == *data, "extent {sequence}");
        }
        // At rest, and its guest's: what its writer freed, it writes no more.
        let version = NewVersion { id: 78, keep_last: None };
        assert_eq!(cell.commit_version(version, true).await.unwrap(), last + 1);
        for spent in [1, 5] {
            let again = cell.write(ExtentId::new(CELL.id, spent), 0, &[1; BLOCK as usize]).await;
            assert!(again.is_err(), "extent {spent} is written again");
        }
        cell.close().await.unwrap();
        let mut taken = bucket.with_closed(&dir);
        assert_eq!(taken.state.last_commit, Some(tag(LOST + 1, last + 1)));
        taken.state.last_commit = went_on.state.last_commit;
        assert_eq!(format!("{:?}", said(&taken)), format!("{:?}", said(&went_on)));
    }

    /// The segments that the taker makes of a lost writer's commits name them by that writer's
    /// tags, by which the next taker, should this one be lost before it clears the peer, knows
    /// those the bucket has.
    #[tokio::test]
    async fn commits_made_again_keep_their_writers_tags() {
        let (bucket, records, went_on, _) = lost_writer().await;
        let dir = directory();
        take_over(&dir, &bucket, LOST, Peer::giving(records, false))
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
        let taken = bucket.with_closed(&dir);
        assert_eq!(format!("{:?}", said(&taken)), format!("{:?}", said(&went_on)));
        for footer in closed(&dir) {
            assert_eq!(footer.epoch, LOST + 1, "{footer:?}");
            let of_lost = |&commit: &u64| writer_of(commit) == LOST;
            assert!(footer.contents.commits.iter().all(of_lost), "{footer:?}");
        }
    }

    /// The last commit's parts didn't all come: it was answered to nobody, and goes, whatever of it
    /// did; the cell is at rest without it. But one in the midst of the log is refused, whichever
    /// of its parts is missing between others.
    #[tokio::test]
    async fn a_commit_that_came_in_part_is_dropped_if_it_is_the_last() {
        let (bucket, records, ..) = lost_writer().await;
        let spanning = records.iter().rposition(|record| !record.completes_commit).unwrap();
        let commit = records[spanning].commit_seq;
        let parts = records.iter().filter(|record| record.commit_seq == commit).count() - 1;
        let first = spanning + 1 - parts;
        assert!(parts >= 2, "commit {commit} is in {parts} segments and another");
        for came in 1..=parts {
            let (dir, case) = (directory(), format!("{came} of {parts} parts"));
            let given = records[..first + came].to_vec();
            let cell = take_over(&dir, &bucket, LOST, Peer::giving(given, false)).await.unwrap();
            assert_eq!(cell.root().unwrap(), b"grown", "{case}");
            let held = |sequence| cell.read(ExtentId::new(CELL.id, sequence), 0, &mut [0; 4096]);
            assert!((20..32).all(|sequence| held(sequence).is_err()), "{case}");
            // The taker's own commit, of nothing, is past it.
            assert_eq!(cell.last_commit().unwrap(), commit, "{case}");
            let version = NewVersion { id: 78, keep_last: None };
            cell.commit_version(version, true).await.expect(&case);
        }

        let mut lacking = records;
        lacking.remove(first + 1);
        let refused = take_over(&directory(), &bucket, LOST, Peer::giving(lacking, false)).await;
        assert!(refused.is_err(), "taken without a part of commit {commit}");
    }
}
