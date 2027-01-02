// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's segments (see the crate's docs): those it tracks, each where it is in its life
//! ([`Phase`]), with the bytes of extents' data it holds; the open segment's closing, its footer
//! of what the commits since it opened changed, each footer following the one before; cladefs: a
//! closed segment's data framed, with its footer, off the commit that closed it (TASK-165.9).
//!
//! Its files only hold the data that the cell's memory points to: nothing is synced, and nothing
//! reads them but the cell that wrote them.

use crate::cell::{Options, Usage};
use crate::dir::{Dir, File};
use crate::extents::Extents;
use crate::framed::{Files, Framed, Source, read_parts};
use crate::framing::{self, Look, Looked, Seen};
use crate::held::Hold;
use crate::layout::{
    Change, Data, Piece, SegmentId, framing_path, held_frees, open_segment_path, segment_path,
};
use crate::peer_wal::record::new_salt;
use crate::raw::{RawEncryption, RawFile};
use crate::timings::{self, Timing, framing as framing_phase};
use anyhow::{Context as _, Error, anyhow, bail, ensure};
use bucket_cell::keys::Ring;
use extent_device::ExtentId;
use extent_frame::segment::{Chain, Contents, Continued, Footer, NewVersion, epoch_of, tag};
use extent_frame::{Keys as _, PART};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(not(madsim))]
type ClockInstant = std::time::Instant;
#[cfg(madsim)]
type ClockInstant = tokio::time::Instant;

/// cladefs: the bytes of a sector of an open segment, whose raw file an encrypted cell encrypts a
/// sector at a time, AES-256-XTS, the sector its tweak (doc-16, TASK-411.5, [`crate::raw`]):
/// which takes no reading, modifying and writing again only if what reaches the segment is whole
/// sectors, at offsets in it and of lengths that are multiples of this (TASK-411.8).
pub(crate) use crate::raw::SECTOR;

/// cladefs: the error of `len` bytes at `offset` that are not whole sectors ([`SECTOR`]), going to
/// the open segment: a write of an extent stored in segments, `offset` in the extent, as its seal
/// copies it whole, from its start; or what a write, or a seal, takes of the segment, `offset` in
/// it. Refused before anything is written (TASK-411.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{len} bytes at {offset}: not whole sectors of {SECTOR} bytes, as an open segment takes")]
pub struct Unsectored {
    pub offset: u64,
    pub len: u64,
}

impl Unsectored {
    /// Fails unless `len` bytes at `offset` are whole sectors.
    pub(crate) fn check(offset: u64, len: u64) -> Result<(), Self> {
        if offset.is_multiple_of(SECTOR) && len.is_multiple_of(SECTOR) {
            Ok(())
        } else {
            Err(Self { offset, len })
        }
    }
}

/// cladefs: how many full segments filled between commits (`Phase::Full`) keep their raw file
/// handles open for fast look-ahead before older full segments close their handles and reopen on
/// demand. Counted in `cladefsd::CELL_OPEN_FILES_BESIDE` (board 12887).
const FULL_OPEN_LIMIT: usize = 2;

/// A successor open segment prepared on disk by [`Segments::prepare_next`] before committing state
/// mutations (board 15015, review 245).
pub(crate) struct PreparedOpen<F> {
    next: SegmentId,
    phase: Phase<F>,
}

/// Where a segment the cell tracks is in its life.
enum Phase<F> {
    /// Taking writes, in its raw file.
    Open { raw: Arc<RawFile<F>> },
    /// cladefs: filled between commits, taking no more writes, which go to the next: the next
    /// commit seals in place what is one run in it, and closes it, its footer naming those runs as
    /// the commit's, which the segments after it go on with, after what the commits before made in
    /// it, as `window` folds them (TASK-92.41). At most [`FULL_OPEN_LIMIT`] full segments keep
    /// `raw` open; excess full segments reopen on demand (board 12887).
    Full { raw: Option<Arc<RawFile<F>>>, encryption: Arc<RawEncryption>, window: Window },
    /// cladefs: closed by commit `last`, its data being framed off the commit, on a thread of its
    /// own, which ends the framing itself ([`Segments::framed`], TASK-153.8): read from its raw
    /// file until then, held strongly so that none of its pages not written back yet are lost with
    /// its last handle (board 16815).
    Framing { raw: Option<Arc<RawFile<F>>>, encryption: Arc<RawEncryption>, last: u64 },
    /// cladefs: its framing failed, which failed the cell: read from its raw file (held strongly
    /// if open, else reopened on demand).
    Failed { raw: Option<Arc<RawFile<F>>>, encryption: Arc<RawEncryption>, error: String },
    /// Closed, and framed: for the uploader until acknowledged in the bucket; an ephemeral cell's,
    /// which the bucket has none of, its own for good. Its framed file, if open, is among those
    /// kept open (`Segments::files`).
    Closed,
}

/// What a commit's record for a backup peer is made from, of a segment the commit sealed extents
/// in ([`Segments::recording`]): its raw file, as stored, which holds the runs sealed; the salt of
/// the segment's records; and the encryption that MACs them, the raw file's.
pub(crate) struct Recording<F> {
    pub file: Arc<F>,
    pub salt: u64,
    pub encryption: Arc<RawEncryption>,
}

/// The raw file of a segment framed, for the records of the commits in it that the cell's backup
/// peer is yet to get ([`Segments::recording`]).
struct Raw<F> {
    /// The last commit the segment's footer names.
    last: u64,
    encryption: Arc<RawEncryption>,
    /// Open still, if its pages may not be written back, as its file is to go with them.
    file: Option<Arc<RawFile<F>>>,
}

/// A segment the cell tracks.
struct Segment<F> {
    phase: Phase<F>,
    /// The bytes of its data.
    len: u64,
    /// The bytes its file takes.
    size: u64,
    /// The bytes of extents' data it holds: pieces of extents not freed.
    live: u64,
    /// The writes to it in progress, and the bytes they reserved: neither live nor dead yet.
    writers: u64,
    pending: u64,
    /// cladefs: the sealed extents the cell holds whose data is in it: what is read in the bucket
    /// once it is acknowledged there, found without going through every extent the cell holds
    /// (TASK-165.8).
    sealed: HashSet<ExtentId>,
    /// cladefs: the bytes of its raw file, from its start, whose writing back has begun, as the
    /// writes to it while open end, and of those, the bytes waited for ([`Segments::write_behind`],
    /// TASK-221).
    written_behind: u64,
    written_back: u64,
    /// cladefs: what its parts' looks ahead saw, for its framing, until it takes them
    /// ([`Segments::see`], TASK-400).
    ahead: Option<Ahead>,
    /// cladefs: its key in the bucket, once its uploader's writer acknowledged it there: it leaves
    /// the cell for the host's cache of objects once no extent's data is in it here (TASK-165.8),
    /// if the object there is its framed file, not stamped anew after a takeover (TASK-165.9). An
    /// ephemeral cell's, none, once framed: nothing else waits for it.
    acknowledged: Option<Option<String>>,
    /// Whether this bucket-backed segment was framed as `Encryption::Sectors` without running
    /// compression sampling (`sector_in_place` backlog mode, or brought so by a hand-over to a
    /// bucket-backed cell; board 19224), so `upload::gather` must check
    /// compressibility before uploading it verbatim via the dense fast path.
    unchecked_sectors: bool,
}

impl<F> Segment<F> {
    fn new(phase: Phase<F>, live: u64) -> Self {
        let (len, size, writers, pending) = (0, 0, 0, 0);
        // cladefs: looked at ahead, encrypted (TASK-411.23, TASK-421).
        let ahead = Some(Ahead::default());
        Self {
            phase,
            len,
            size,
            live,
            writers,
            pending,
            sealed: HashSet::new(),
            written_behind: 0,
            written_back: 0,
            ahead,
            acknowledged: None,
            unchecked_sectors: false,
        }
    }

    /// A write of `len` bytes at `at` in it is done, `live` of them holding extents' data: returns
    /// whether none is in progress in it any more. cladefs: its parts it made whole wait for a look
    /// ahead, in `seeing` ([`Segments::see`]).
    fn done(&mut self, (at, len): (u64, u64), live: u64, seeing: &mut Vec<u64>) -> bool {
        self.writers -= 1;
        self.pending -= len;
        self.live += live;
        self.ended(at, len, seeing);
        self.writers == 0
    }

    /// cladefs: the `len` bytes at `at` in it are written, by a write that ended or an append: the
    /// parts this made whole, all their bytes written, which change no more, wait for a look ahead,
    /// in `seeing`, if its framing is yet to take its looks (TASK-400).
    fn ended(&mut self, at: u64, len: u64, seeing: &mut Vec<u64>) {
        if let Some(ahead) = &mut self.ahead {
            seeing.extend(ahead.ended(at, len));
        }
    }

    /// Whether reaping lets it go: no extent's data is in it, nor write in progress, and it is
    /// closed and acknowledged in the bucket, or an ephemeral cell's (TASK-165.9, board 6905).
    fn is_empty(&self) -> bool {
        matches!(self.phase, Phase::Closed)
            && self.acknowledged.is_some()
            && self.live == 0
            && self.writers == 0
    }

    /// cladefs: panics unless what it counts of itself, segment `number`, is what it holds
    /// (TASK-160.16): `pieces` of extents' data, and the sealed extents `sealed`.
    #[cfg(any(test, feature = "audit"))]
    fn audit(&self, number: SegmentId, pieces: &[Piece], sealed: &BTreeSet<ExtentId>) {
        for piece in pieces {
            assert!(piece.offset + piece.len <= self.len, "{piece:?} past {number:?}'s data");
        }
        let live: u64 = pieces.iter().map(|piece| piece.len).sum();
        assert_eq!(self.live, live, "the bytes of extents' data {number:?} holds");
        assert!(self.writers > 0 || self.pending == 0, "{number:?}, pending, unwritten");
        let seated: BTreeSet<ExtentId> = self.sealed.iter().copied().collect();
        assert_eq!(&seated, sealed, "the extents sealed in {number:?}");
        if !matches!(self.phase, Phase::Closed) {
            assert_eq!(self.size, self.len, "{number:?}'s raw file, its data");
        }
    }
}

/// The segments a cell tracks: those its extents' data is in, its own, taking writes or not,
/// and those it inherited that it holds otherwise than the state it shares does, having let
/// extents in them go. It holds the others, untracked, as that state does. Its own segments' files
/// it keeps open itself: the open segment's, and one's being framed, which their phases hold, and
/// closed ones', at most `Options::open_files` but for those reads use, the least lately read
/// closing as more open.
///
/// One segment is open, which writes go to. It closes at a commit, or between commits, its footer
/// what the commits since it opened changed ([`Window`]); and another opens. Its footer follows
/// the one closed before it, as the chain of the footers' writer stamps it. cladefs: filled between
/// commits, it waits, full, for the next commit, which closes it, sealing in place what is one run
/// in it (TASK-92.41).
pub(crate) struct Segments<F> {
    tracked: BTreeMap<SegmentId, Segment<F>>,
    /// cladefs: those reaping lets go of ([`Segment::is_empty`]), but for those kept: so that a
    /// commit looks over them alone, not every segment the cell tracks, thousands as it grows
    /// (TASK-92.16).
    empty: BTreeSet<SegmentId>,
    /// The segment taking writes.
    open: SegmentId,
    /// cladefs: the bytes of its data as of the last commit: those after, the writes since
    /// ([`Segments::filling`]).
    committed_len: u64,
    /// cladefs: those filled since the last commit, oldest first, which the next closes
    /// ([`Phase::Full`]): the first alone may hold commits, those made before it filled.
    full: Vec<SegmentId>,
    /// cladefs: subset of `full` whose `Phase::Full::raw` handle is still open (`Some`), tracked
    /// separately so eviction in [`Segments::fill`] is O(1) rather than scanning every prior
    /// evicted full segment (review 949 #5463).
    full_open: BTreeSet<SegmentId>,
    /// When it opened.
    opened: ClockInstant,
    /// When data was last written to the open segment (hotbed question 534).
    last_written: Option<ClockInstant>,
    /// Whether the next commit closes it, whatever it holds.
    close_wanted: bool,
    /// cladefs: the versions the next commit cuts at its end, which close the open segment
    /// (TASK-476).
    cutting: Vec<NewVersion>,
    /// What the commits since it opened changed, which its footer records.
    window: Window,
    /// cladefs: the chain of the footers' writer, the writer of the cell in object storage, as the
    /// cell opened, which stamps each footer with its place: its number, its writer's epoch
    /// and its floor of the cell's next sequence number. Without one, the footers are of epoch 0,
    /// numbered on from the segment open as the cell was opened, one for each segment closed.
    chain: Chain,
    /// The epoch of the writer that made the commits recorded, which their tags name: the chain's,
    /// but while the commits of a writer lost are made again here ([`Segments::commits_of`]).
    made_by: u64,
    /// The closed segments' framed files kept open.
    files: Files<SegmentId, F>,
    /// cladefs: the segments whose framings are running, each of which ends itself (TASK-153.8).
    framing: BTreeSet<SegmentId>,
    /// The segments framed whose raw files are still there ([`Segments::retire`]).
    raw: BTreeMap<SegmentId, Raw<F>>,
    /// cladefs: what the salts of the records of this opening's segments are of ([`new_salt`]).
    lifetime: u64,
    /// cladefs: the cell's keys, which its segments are framed and read under (TASK-411.3).
    keys: Arc<Ring>,
    /// cladefs: the parts of segments written whole since the cell last took them, to look at
    /// ahead of their framings ([`Segments::take_seeing`], TASK-400).
    seeing: Vec<(SegmentId, u64)>,
    /// cladefs: whether its cell is ephemeral (doc-25, TASK-698.2, board 6905): segments closed
    /// frame in place as `Encryption::Sectors` without compression and are read sector-by-sector
    /// so freed runs can be punched in place.
    ephemeral: bool,
    /// When `true` on a bucket-backed cell (board 17310), newly closed
    /// segments frame in place as `Encryption::Sectors` so dead 4 KiB sectors can be punched out
    /// locally before S3 upload, while compressed segments closed before are read as ever.
    sector_in_place: bool,
    /// Closed bucket-backed `Encryption::Sectors` segments that have had dead sectors punched out
    /// via `local-punch`, requiring sector-by-sector `Source::Raw` reads for surviving sibling
    /// extents (board 17310).
    punched: BTreeSet<SegmentId>,
    /// cladefs: the runs of an ephemeral cell's segments let go of, to give back now
    /// ([`Segments::take_punches`]), and those to give back once their segments are framed.
    punches: Vec<(SegmentId, u64, u64)>,
    punches_unframed: BTreeMap<SegmentId, Vec<(u64, u64)>>,
}

/// cladefs: a segment the cell let go of, no extent being in it any more, acknowledged in the
/// bucket, or an ephemeral cell's, with its key there if its file is the object there, which goes
/// into the host's cache (TASK-165.8).
pub(crate) type Reaped = (SegmentId, Option<String>);

impl<F: File> Segments<F> {
    /// The segments of `cell`, opened as of commit `epoch`: those a hand-over brought, `tracked`,
    /// each with the bytes of extents' data it holds and whether it is already acknowledged, as an
    /// ephemeral cell's are, whose files must be there; and another, open, `next`, past them. Its
    /// footer, and those after it, `chain` stamps. At most `open_files` of their files stay open
    /// between reads. cladefs: framed and read under `keys`, the cell's (TASK-411.3, board 6905).
    pub fn open<D: Dir<File = F>>(
        dir: &D,
        (cell, tracked): (u64, BTreeMap<SegmentId, (u64, bool)>),
        (epoch, next, chain): (u64, u64, Chain),
        (open_files, keys): (usize, Arc<Ring>),
        ephemeral: bool,
    ) -> Result<Self, Error> {
        let mut segments = BTreeMap::new();
        for (id, (live, acked)) in tracked {
            ensure!(id.cell == cell, "{id:?} is another cell's");
            let path = segment_path(id);
            let file = dir.open(&path, true).with_context(|| format!("segment {path}"))?;
            // cladefs: its trailer and table, a block, not its footer (TASK-92.16).
            let parts = read_parts(&file, &keys.of(cell))?
                .ok_or_else(|| anyhow!("{path} is not a whole framed file"))?;
            if ephemeral {
                ensure!(
                    matches!(parts.frame.encryption, extent_frame::Encryption::Sectors { .. }),
                    "ephemeral segment {path} is not sector-encrypted"
                );
            }
            let unchecked_sectors = !ephemeral
                && matches!(parts.frame.encryption, extent_frame::Encryption::Sectors { .. });
            let segment = Segment {
                len: parts.frame.data_len,
                size: parts.frame.size(),
                ahead: None,
                acknowledged: acked.then_some(None),
                unchecked_sectors,
                ..Segment::new(Phase::Closed, live)
            };
            segments.insert(id, segment);
        }
        Self::opened(dir, (cell, segments), (epoch, next, chain), (open_files, keys), ephemeral)
    }

    /// cladefs: the segments `segments` of `cell`, as their opening found them, with another, open,
    /// `next`, past them, as [`Segments::open`] says; ephemeral, if `ephemeral` (TASK-698.2).
    fn opened<D: Dir<File = F>>(
        dir: &D,
        (cell, mut segments): (u64, BTreeMap<SegmentId, Segment<F>>),
        (epoch, next, chain): (u64, u64, Chain),
        (open_files, keys): (usize, Arc<Ring>),
        ephemeral: bool,
    ) -> Result<Self, Error> {
        let open = SegmentId { cell, number: next };
        let lifetime = {
            let mut bytes = [0; 24];
            for (at, word) in [cell, epoch, next].into_iter().enumerate() {
                bytes[at * 8..][..8].copy_from_slice(&word.to_le_bytes());
            }
            rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
                &bytes,
                &rapidhash::v1::DEFAULT_RAPID_SECRETS,
            )
        };
        let (dek, key) = keys.try_encrypting()?;
        let phase = create_open(dir, open, (&dek, key))?;
        segments.insert(open, Segment::new(phase, 0));
        // cladefs: a kept one no extent is in, reaping lets go of (TASK-698.2).
        let empty = segments.iter().filter(|(_, segment)| segment.is_empty());
        let empty = empty.map(|(&number, _)| number).collect();
        Ok(Self {
            tracked: segments,
            empty,
            open,
            committed_len: 0,
            full: Vec::new(),
            full_open: BTreeSet::new(),
            opened: ClockInstant::now(),
            last_written: None,
            close_wanted: false,
            cutting: Vec::new(),
            window: Window::starting(cell, epoch + 1),
            chain,
            made_by: chain.epoch(),
            files: Files::new(open_files),
            framing: BTreeSet::new(),
            raw: BTreeMap::new(),
            lifetime,
            keys,
            seeing: Vec::new(),
            ephemeral,
            sector_in_place: ephemeral,
            punched: BTreeSet::new(),
            punches: Vec::new(),
            punches_unframed: BTreeMap::new(),
        })
    }

    /// Whether segment `number` was framed as `Encryption::Sectors` without compression sampling
    /// (`sector_in_place` backlog framing, or brought so by a hand-over to a bucket-backed cell;
    /// board 19224).
    pub fn is_unchecked_sectors(&self, number: SegmentId) -> bool {
        self.tracked.get(&number).is_some_and(|s| s.unchecked_sectors)
    }

    /// Toggles in-place `Encryption::Sectors` framing for newly closed segments on
    /// bucket-backed cells during upload backlogs (board 17310).
    pub fn set_sector_in_place(&mut self, enabled: bool) {
        self.sector_in_place = self.ephemeral || enabled;
    }

    /// Marks `number` as having punched dead 1 MiB parts (board 17310).
    pub fn mark_punched(&mut self, number: SegmentId) {
        self.punched.insert(number);
    }

    /// The segment taking writes.
    pub fn open_segment(&self) -> SegmentId {
        self.open
    }

    /// Whether the open segment takes `len` bytes more and holds no more than `limit`
    /// (`Options::segment_limit`).
    pub fn fits(&self, len: u64, limit: u64) -> bool {
        self.tracked[&self.open].len + len <= limit
    }

    /// Changes segment `number` as `change` says, keeping count of whether it is empty.
    fn change<T>(&mut self, number: SegmentId, change: impl FnOnce(&mut Segment<F>) -> T) -> T {
        let changed = change(self.tracked.get_mut(&number).unwrap());
        self.note(number);
        changed
    }

    /// Notes whether segment `number`, tracked, is empty ([`Segment::is_empty`]), as it changed.
    fn note(&mut self, number: SegmentId) {
        if self.tracked[&number].is_empty() {
            self.empty.insert(number);
        } else {
            self.empty.remove(&number);
        }
    }

    /// Reserves `len` bytes of the open segment for a write: the segment, its raw file, and where
    /// in it the write goes. The write is in progress until it is done: held ([`Segments::held`]),
    /// or dropped ([`Segments::dropped`]). cladefs: refused, nothing reserved, unless they are
    /// whole sectors ([`Unsectored`], TASK-411.8).
    pub fn reserve(&mut self, len: u64) -> Result<(SegmentId, Arc<RawFile<F>>, u64), Unsectored> {
        let open = self.open;
        Unsectored::check(self.tracked[&open].len, len)?;
        if len > 0 {
            self.last_written = Some(ClockInstant::now());
        }
        Ok(self.change(open, |segment| {
            let Phase::Open { raw: file, .. } = &segment.phase else {
                unreachable!("the open segment is open")
            };
            let (file, at) = (file.clone(), segment.len);
            segment.len += len;
            segment.size += len;
            segment.writers += 1;
            segment.pending += len;
            (open, file, at)
        }))
    }

    /// A write of `len` bytes at `at` in segment `number` is done, and the segment holds what it
    /// wrote, extents' data: returns whether none is in progress in it any more.
    pub fn held(&mut self, number: SegmentId, (at, len): (u64, u64)) -> bool {
        self.ended(number, (at, len), len)
    }

    /// A write of `len` bytes at `at` in segment `number` is done, and holds nothing: abandoned, or
    /// to an extent freed since it began; what it wrote is dead space. Returns whether none is in
    /// progress in the segment any more.
    pub fn dropped(&mut self, number: SegmentId, (at, len): (u64, u64)) -> bool {
        self.ended(number, (at, len), 0)
    }

    /// A write of `len` bytes at `at` in segment `number` is done, `live` of them extents' data.
    fn ended(&mut self, number: SegmentId, (at, len): (u64, u64), live: u64) -> bool {
        let mut seeing = Vec::new();
        let idle = self.change(number, |segment| segment.done((at, len), live, &mut seeing));
        self.seeing.extend(seeing.into_iter().map(|part| (number, part)));
        idle
    }

    /// The data of `piece` is in its segment no more: freed, or moved. cladefs: of an ephemeral
    /// cell's, nothing reads it any more, and it is given back ([`Segments::take_punches`],
    /// TASK-698.2, board 6905).
    pub fn let_go(&mut self, piece: &Piece) {
        self.change(piece.segment, |segment| segment.live -= piece.len);
        if self.ephemeral {
            match self.is_framed(piece.segment) {
                true => self.punches.push((piece.segment, piece.offset, piece.len)),
                false => {
                    let waiting = self.punches_unframed.entry(piece.segment).or_default();
                    waiting.push((piece.offset, piece.len));
                }
            }
        }
    }

    /// cladefs: the runs let go of, of the segments framed, to give back (doc-25, TASK-698.2):
    /// those of segments not framed yet wait for that, and those of segments gone went with them.
    pub fn take_punches(&mut self) -> Vec<(SegmentId, u64, u64)> {
        let mut punches = std::mem::take(&mut self.punches);
        punches.retain(|(segment, ..)| self.tracked.contains_key(segment));
        punches
    }

    /// Whether there is something to give back ([`Segments::take_punches`]), or a segment to let go
    /// of ([`Segments::reap`]).
    pub fn has_waste(&self) -> bool {
        !self.punches.is_empty() || !self.empty.is_empty()
    }

    /// Queues `punches` again, deferred because an in-flight read pinned their segment (board
    /// 15828, review 460 #2930), or refused by the disk.
    pub fn requeue_punches(&mut self, punches: impl IntoIterator<Item = (SegmentId, u64, u64)>) {
        self.punches.extend(punches);
    }

    /// Appends `len` bytes of an extent's data, sealed in one run, to the open segment, which
    /// holds them: returns its raw file, and where in it they go. cladefs: written once its caller
    /// says so ([`Segments::appended`]); refused, nothing appended, unless they are whole sectors
    /// ([`Unsectored`], TASK-411.8).
    pub fn append(&mut self, len: u64) -> Result<(Arc<RawFile<F>>, u64), Unsectored> {
        Unsectored::check(self.tracked[&self.open].len, len)?;
        if len > 0 {
            self.last_written = Some(ClockInstant::now());
        }
        Ok(self.change(self.open, |segment| {
            let Phase::Open { raw: file, .. } = &segment.phase else {
                unreachable!("the open segment is open")
            };
            let (file, at) = (file.clone(), segment.len);
            segment.len += len;
            segment.size += len;
            segment.live += len;
            (file, at)
        }))
    }

    /// cladefs: the `len` bytes appended at `at` to segment `number` ([`Segments::append`]) are
    /// written: the parts this made whole wait for a look ahead (TASK-400).
    pub fn appended(&mut self, number: SegmentId, at: u64, len: u64) {
        let mut seeing = Vec::new();
        self.tracked.get_mut(&number).unwrap().ended(at, len, &mut seeing);
        self.seeing.extend(seeing.into_iter().map(|part| (number, part)));
    }

    /// cladefs: what of segment `number`'s raw file to write back, a write to which, while it is
    /// open, ended at `end` in it (TASK-221): what was written since the writing back last began,
    /// to begin writing back, if [`WRITE_BEHIND`] bytes or more; and what was begun more than
    /// [`WRITTEN_BEHIND_MOST`] bytes before `end`, to wait for. Writes end out of order: what one
    /// of those before it hasn't written yet, its framing writes back.
    pub fn write_behind(&mut self, number: SegmentId, end: u64) -> Option<Behind<F>> {
        let segment = self.tracked.get_mut(&number)?;
        let Phase::Open { raw, .. } = &segment.phase else { return None };
        let from = segment.written_behind;
        if end < from + WRITE_BEHIND {
            return None;
        }
        segment.written_behind = end;
        let back = segment.written_back;
        let wait = end.checked_sub(WRITTEN_BEHIND_MOST).filter(|&to| to > back).map(|to| {
            segment.written_back = to;
            (back, to - back)
        });
        Some(Behind { raw: raw.file().clone(), begin: (from, end - from), wait })
    }

    /// cladefs: the parts of segments written whole since this was last asked, to look at ahead of
    /// their framings, which read them no more if they frame them in place ([`Segments::see`],
    /// TASK-400).
    pub fn take_seeing(&mut self) -> Vec<(SegmentId, u64)> {
        std::mem::take(&mut self.seeing)
    }

    /// cladefs: segment `number`'s raw file, to look at a part of ahead of its framing, if its
    /// framing is yet to take its parts' looks (TASK-400); the look at its parts seen so far,
    /// which says whether to pack the next ahead too ([`framing::see`]); and whether the cell is
    /// ephemeral, whose look-ahead is raw-only ([`framing::see_raw`], board 11365).
    pub fn see(&self, number: SegmentId) -> Option<(Arc<RawFile<F>>, Look, bool)> {
        let segment = self.tracked.get(&number)?;
        let look = segment.ahead.as_ref()?.look;
        match &segment.phase {
            Phase::Open { raw, .. }
            | Phase::Full { raw: Some(raw), .. }
            | Phase::Framing { raw: Some(raw), .. } => {
                Some((raw.clone(), look, self.ephemeral || self.sector_in_place))
            }
            Phase::Full { raw: None, .. }
            | Phase::Framing { raw: None, .. }
            | Phase::Failed { .. }
            | Phase::Closed => None,
        }
    }

    /// cladefs: a look ahead at part `part` of segment `number` saw `seen`, and packed it, `held`,
    /// if it did: for its framing, which takes them ([`Segments::take_seen`]), if it is yet to.
    pub fn saw(&mut self, number: SegmentId, part: u64, seen: Seen, held: Option<Hold>) {
        let ahead = self.tracked.get_mut(&number).and_then(|segment| segment.ahead.as_mut());
        if let Some(ahead) = ahead {
            ahead.saw(part, seen, held);
        }
    }

    /// cladefs: what the looks ahead at segment `number`'s parts took, by part, which its framing
    /// takes as it begins: none are taken after (TASK-400).
    pub fn take_seen(&mut self, number: SegmentId) -> Vec<Option<Looked>> {
        let segment = self.tracked.get_mut(&number);
        segment.and_then(|segment| segment.ahead.take()).map_or_else(Vec::new, |ahead| ahead.looked)
    }

    /// cladefs: segment `number`, closed, is acknowledged in the bucket, its object there at `key`
    /// if its framed file is that object (TASK-165.8): the extents sealed in it, which it returns,
    /// are read there from now on, and it leaves the cell once no extent's data is in it here,
    /// the next reaping letting it go as such ([`Reaped`]).
    pub fn acknowledge(&mut self, number: SegmentId, key: Option<&str>) -> Vec<ExtentId> {
        if !self.tracked.contains_key(&number) {
            return Vec::new();
        }
        self.change(number, |segment| {
            segment.acknowledged = Some(key.map(str::to_owned));
            segment.sealed.iter().copied().collect()
        })
    }

    /// cladefs: `extent`, sealed, holds `data` from now on: in the segments, if in any, which say
    /// so once acknowledged in the bucket (TASK-165.8).
    pub fn place(&mut self, extent: ExtentId, data: &Data) {
        self.seat(extent, data, true);
    }

    /// cladefs: `extent`, sealed, holds `data` no more: it was freed, or moved.
    pub fn displace(&mut self, extent: ExtentId, data: &Data) {
        self.seat(extent, data, false);
    }

    /// Notes that `extent`, sealed, is in the segments `data` names, if `seated`, or not.
    fn seat(&mut self, extent: ExtentId, data: &Data, seated: bool) {
        let Data::Pieces(pieces) = data else { return };
        for piece in pieces {
            let sealed = &mut self.tracked.get_mut(&piece.segment).unwrap().sealed;
            if seated {
                sealed.insert(extent);
            } else {
                sealed.remove(&extent);
            }
        }
    }

    /// cladefs: the writes in progress to the segment a closing between commits closes: the first
    /// filled since the last commit, if any, else the open one (`LocalCell::close_now`).
    pub fn closing_writers(&self) -> u64 {
        self.tracked[self.full.first().unwrap_or(&self.open)].writers
    }

    /// cladefs: whether a segment filled since the last commit waits for the next
    /// ([`Phase::Full`]).
    pub fn has_full(&self) -> bool {
        !self.full.is_empty()
    }

    /// cladefs: whether a write is in progress in a segment filled since the last commit, which the
    /// next commit closes ([`Segments::close_full`]): a commit that doesn't wait for the writes in
    /// progress would frame it without that write's bytes (board 14725).
    pub fn full_written_to(&self) -> bool {
        self.full.iter().any(|number| self.tracked[number].writers > 0)
    }

    /// cladefs: whether the guest is filling the segment a closing between commits would close
    /// (TASK-92.41, hotbed question 534): one filled since the last commit, the open one past
    /// [`FILLING`] written since the last commit, or the open one past [`FILLING_BURST`] total
    /// bytes with writes arriving within [`FILLING_ACTIVE`] across frequent commits. Its next
    /// commit seals in place what is one run in it; closed first, the commit copies out all of it,
    /// up to a segment and an extent, and closing mid-burst slices commit-heavy streams into tiny
    /// segments.
    pub fn filling(&self) -> bool {
        let open_len = self.tracked[&self.open].len;
        let written = open_len.saturating_sub(self.committed_len);
        let active_burst = open_len >= FILLING_BURST
            && self.last_written.is_some_and(|at| at.elapsed() < FILLING_ACTIVE);
        self.has_full() || written >= FILLING || active_burst
    }

    /// Has the next commit close the open segment, whatever it holds.
    pub fn want_close(&mut self) {
        self.close_wanted = true;
    }

    /// cladefs: has the next commit cut the version `cut` at its end, which its contents name, and
    /// close the open segment, whose footer names the version (doc-18, TASK-476).
    pub fn close_for_version(&mut self, cut: NewVersion) {
        self.close_wanted = true;
        self.cutting.push(cut);
    }

    /// Whether the open segment holds commits up to `epoch`, the last, which closing it records.
    /// cladefs: or the first full one, which holds those made before it filled, the open segment
    /// none since (TASK-92.41).
    pub fn has_commits(&self, epoch: u64) -> bool {
        match self.full.first() {
            Some(&first) => self.full_window(first).first <= epoch,
            None => self.window.first <= epoch,
        }
    }

    /// cladefs: what the commits made in segment `number`, full, folded ([`Phase::Full`]).
    fn full_window(&self, number: SegmentId) -> &Window {
        match &self.tracked[&number].phase {
            Phase::Full { window, .. } => window,
            _ => unreachable!("{number:?}, filled since the last commit, is full"),
        }
    }

    /// cladefs: whether a commit seals an extent in one run of segment `number` where it is: in the
    /// open segment, or in one filled since the last commit (TASK-92.41).
    pub fn seals_in(&self, number: SegmentId) -> bool {
        number == self.open || self.full.contains(&number)
    }

    /// What the records of the commits in segment `number`, for a backup peer, are made from: its
    /// raw file, there until they are ([`Segments::retire`]).
    pub fn recording<D: Dir<File = F>>(
        &self,
        dir: &D,
        number: SegmentId,
    ) -> Result<Recording<F>, Error> {
        let (raw, encryption) = match self.tracked.get(&number).map(|segment| &segment.phase) {
            Some(Phase::Open { raw }) => (Some(raw), raw.encryption()),
            Some(
                Phase::Full { raw, encryption, .. }
                | Phase::Framing { raw, encryption, .. }
                | Phase::Failed { raw, encryption, .. },
            ) => (raw.as_ref(), encryption),
            Some(Phase::Closed) | None => {
                let raw = self.raw.get(&number);
                let raw = raw.ok_or_else(|| anyhow!("{number:?}'s raw file went"))?;
                (raw.file.as_ref(), &raw.encryption)
            }
        };
        let file = match raw {
            Some(raw) => raw.file().clone(),
            None => {
                let path = open_segment_path(number);
                Arc::new(dir.open(&path, true).with_context(|| format!("opening {path}"))?)
            }
        };
        let salt = new_salt(self.lifetime, number);
        Ok(Recording { file, salt, encryption: encryption.clone() })
    }

    /// cladefs: the bytes of segment `number`'s data.
    pub fn len(&self, number: SegmentId) -> u64 {
        self.tracked.get(&number).map_or(0, |segment| segment.len)
    }

    /// cladefs: the next bucket segment number this cell's chain will stamp on its open segment
    /// when it closes, used by fast WAL large-extent pre-upload (doc-29).
    pub fn next_bucket_segment(&self) -> u64 {
        self.chain.next_segment()
    }

    /// cladefs: the bytes of the extents the open segment's commits sealed, in its data and in
    /// files of their own: what closing it uploads, and not
    /// the writes no commit sealed yet, which no upload takes (TASK-165.9); and the first full
    /// one's (TASK-92.41).
    pub fn open_bytes(&self) -> u64 {
        self.window.sealed_bytes
            + self.full.first().map_or(0, |&first| self.full_window(first).sealed_bytes)
    }

    /// Records commit `epoch`, which changed `changes`, and set its root and the cell's
    /// capacity, if it set them, `extents` the cell's extents as of it, its extents sealed in
    /// the open segment or in files of their own, `next_sequence` the cell's next sequence
    /// number: its contents, as the chain tags it, fold into the open segment's footer to be
    /// ([`Window`]), with the forks it makes ([`Segments::close_for_fork`]). cladefs: and those it
    /// sealed in one run of a segment filled since the last commit, the runs it goes on with, into
    /// that one's, its continuation ([`Continued`], TASK-92.41). Returns the record of each, by its
    /// segment, in the order of the segments, the open one's last.
    pub fn record(
        &mut self,
        epoch: u64,
        changes: &[Change],
        (root, capacity): (Option<&[u8]>, Option<u64>),
        extents: &Extents,
        next_sequence: u64,
    ) -> Result<Vec<(SegmentId, Contents)>, Error> {
        let commit = tag(self.made_by, epoch);
        let (mut contents, mut runs) = commit_contents((self.open, &self.full), changes, extents)?;
        let mut records = Vec::with_capacity(self.full.len() + 1);
        for &number in &self.full {
            let extents = runs.remove(&number).unwrap_or_default();
            let record =
                Contents { continued: Some(Continued { commit, extents }), ..Contents::default() };
            let Phase::Full { window, .. } = &mut self.tracked.get_mut(&number).unwrap().phase
            else {
                unreachable!("{number:?}, filled since the last commit, is full")
            };
            window.fold(&record);
            records.push((number, record));
        }
        contents.commits = vec![commit];
        contents.root = root.map(<[u8]>::to_vec);
        contents.capacity = capacity;
        contents.next_sequence = next_sequence;
        contents.versions = std::mem::take(&mut self.cutting);
        self.window.fold(&contents);
        self.committed_len = self.tracked[&self.open].len;
        records.push((self.open, contents));
        Ok(records)
    }

    /// The commits recorded from now on are those the writer of epoch `writer` made, and their tags
    /// say so; without one, the chain's writer's. A commit made again keeps its tag, by which a
    /// host holding it otherwise, or the bucket, knows it for the one it has.
    pub fn commits_of(&mut self, writer: Option<u64>) {
        self.made_by = writer.unwrap_or(self.chain.epoch());
    }

    /// cladefs: records commit `epoch`, a relocation's, which moved `changes`, `moved` bytes of
    /// extents into the open segment, and changed nothing else ([`Segments::record`], doc-27):
    /// none filled since the last commit, its runs all in the open segment. What the guest wrote
    /// in it since its last commit, which no commit sealed, it leaves as written since: the next
    /// commit seals it in place, and the guest is filling it as before ([`Segments::filling`]).
    pub fn record_moves(
        &mut self,
        epoch: u64,
        changes: &[Change],
        extents: &Extents,
        next_sequence: u64,
        moved: u64,
    ) -> Result<Vec<(SegmentId, Contents)>, Error> {
        ensure!(self.full.is_empty(), "a relocation's commit after a segment filled");
        let commit = tag(self.made_by, epoch);
        let (mut contents, runs) = commit_contents((self.open, &self.full), changes, extents)?;
        ensure!(runs.is_empty(), "a relocation's commit going on with a segment filled");
        contents.commits = vec![commit];
        contents.next_sequence = next_sequence;
        self.window.fold(&contents);
        self.committed_len += moved;
        Ok(vec![(self.open, contents)])
    }

    /// cladefs: records commit `epoch`, a version's, which changes nothing but cuts the versions
    /// asked for ([`Segments::close_for_version`]) at its end ([`Segments::record`], boards 14745,
    /// 14746): none filled since the last commit. What the guest wrote in the open segment since
    /// its last commit it leaves as written since, as a relocation's commit does
    /// ([`Segments::record_moves`]).
    pub fn record_cut(
        &mut self,
        epoch: u64,
        capacity: Option<u64>,
        extents: &Extents,
        next_sequence: u64,
    ) -> Result<Vec<(SegmentId, Contents)>, Error> {
        ensure!(self.full.is_empty(), "a version's commit after a segment filled");
        let commit = tag(self.made_by, epoch);
        let (mut contents, runs) = commit_contents((self.open, &self.full), &[], extents)?;
        ensure!(runs.is_empty(), "a version's commit going on with a segment filled");
        contents.commits = vec![commit];
        contents.capacity = capacity;
        contents.next_sequence = next_sequence;
        contents.versions = std::mem::take(&mut self.cutting);
        self.window.fold(&contents);
        Ok(vec![(self.open, contents)])
    }

    /// Whether the open segment is to close, as `options` say, once no write is in progress in
    /// it: full, old, wanted closed, or at a fork.
    pub fn due(&self, options: &Options) -> bool {
        let open = &self.tracked[&self.open];
        let old = open.len > 0 && self.opened.elapsed() >= options.segment_age;
        // cladefs: or, in a simulation, at any commit, closing segments of any size (doc-24).
        let early = open.len > 0 && bucket_cell::buggify!(0.1);
        open.writers == 0 && (open.len >= options.segment_size || old || self.close_wanted || early)
    }

    /// Prepares the next open segment's raw file and encryption without mutating `self`, so a
    /// caller that must close atomically (such as a version cut) can reserve it before recording
    /// commits (board 15015, review 245).
    pub fn prepare_next<D: Dir<File = F>>(&self, dir: &D) -> Result<PreparedOpen<F>, Error> {
        let number = self.open;
        debug_assert!(self.full.is_empty(), "{number:?} closes before those filled before it");
        let next = SegmentId { number: number.number + 1, ..number };
        let (dek, key) = self.keys.try_encrypting()?;
        Ok(PreparedOpen { next, phase: create_open(dir, next, (&dek, key))? })
    }

    /// Infallibly closes the open segment using a successor already prepared by
    /// [`Segments::prepare_next`].
    pub fn close_with_prepared(
        &mut self,
        prepared: PreparedOpen<F>,
        epoch: u64,
        next_sequence: u64,
    ) -> Unframed<F> {
        let number = self.open;
        debug_assert!(self.full.is_empty(), "{number:?} closes before those filled before it");
        let PreparedOpen { next, phase } = prepared;
        debug_assert_eq!(next, SegmentId { number: number.number + 1, ..number });
        let window = std::mem::replace(&mut self.window, Window::starting(number.cell, epoch + 1));
        let last = window.last.or_else(|| Some(tag(self.made_by, epoch)));
        let unframed = self.seal_off(number, (window, last), epoch, next_sequence);
        self.tracked.insert(next, Segment::new(phase, 0));
        self.open = next;
        self.committed_len = 0;
        self.opened = ClockInstant::now();
        self.last_written = None;
        self.close_wanted = false;
        unframed
    }

    /// Closes the open segment, after commit `epoch`, the cell's next sequence number
    /// `next_sequence`: its footer, of what the commits since it opened changed, stamped by the
    /// chain, after its data, to be framed in a file of its own, as object storage keeps segments;
    /// and opens the next, in `dir`. Nothing changes if it fails.
    pub fn close<D: Dir<File = F>>(
        &mut self,
        dir: &D,
        epoch: u64,
        next_sequence: u64,
    ) -> Result<Unframed<F>, Error> {
        let prepared = self.prepare_next(dir)?;
        Ok(self.close_with_prepared(prepared, epoch, next_sequence))
    }

    /// cladefs: closes the first segment filled since the last commit, holding commits, after
    /// commit `epoch`, the last, between commits, as [`Segments::close`] closes the open one: for
    /// an uploader to take the commits in it without waiting for the next (`LocalCell::close_now`).
    /// What was written to it since, the next commit copies out (TASK-92.41).
    pub fn close_first_full(&mut self, epoch: u64, next_sequence: u64) -> Unframed<F> {
        let number = self.full.remove(0);
        let window = self.take_full(number);
        let last = window.last;
        self.seal_off(number, (window, last), epoch, next_sequence)
    }

    /// cladefs: closes the segments filled since the last commit, commit `epoch`, which sealed in
    /// them what was one run in each ([`Segments::record`]), in the order they filled: their
    /// footers name the runs the commit goes on with past them, which the open segment ends, after
    /// what the commits before made in them (TASK-92.41).
    pub fn close_full(&mut self, epoch: u64, next_sequence: u64) -> Vec<Unframed<F>> {
        let full = std::mem::take(&mut self.full);
        if !full.is_empty() {
            SPANNING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let windows: Vec<_> = full.iter().map(|&number| (number, self.take_full(number))).collect();
        (windows.into_iter())
            .map(|(number, window)| {
                let last = window.last;
                self.seal_off(number, (window, last), epoch, next_sequence)
            })
            .collect()
    }

    /// cladefs: what the commits made in segment `number`, full, folded, which it holds no more,
    /// closing.
    fn take_full(&mut self, number: SegmentId) -> Window {
        let phase = &mut self.tracked.get_mut(&number).unwrap().phase;
        match phase {
            Phase::Full { window, .. } => std::mem::take(window),
            _ => unreachable!("{number:?}, filled since the last commit, is full"),
        }
    }

    /// cladefs: segment `number`, open or full, closes after commit `epoch`, the last whose data is
    /// in it ([`Phase::Framing`]): its footer, of what `window` folds, naming `last`, its last
    /// commit, if any, stamped by the chain, the cell's next sequence number `next_sequence`. Its
    /// data, unless no extent's is in it, nor write in progress, which is framed then as none, its footer alone: a
    /// segment filled whose extents a commit copied out, or freed.
    fn seal_off(
        &mut self,
        number: SegmentId,
        (window, last): (Window, Option<u64>),
        epoch: u64,
        next_sequence: u64,
    ) -> Unframed<F> {
        let commits = last.map(|last| vec![last]).unwrap_or_default();
        let footer = self.chain.close(window.contents(commits, next_sequence));
        let segment = self.tracked.get_mut(&number).unwrap();
        let (raw, encryption) = match &segment.phase {
            Phase::Open { raw, .. } => (Some(raw.clone()), raw.encryption().clone()),
            Phase::Full { raw, encryption, .. } => {
                self.full_open.remove(&number);
                (raw.clone(), encryption.clone())
            }
            _ => unreachable!("{number:?}, closing, is open or full"),
        };
        segment.phase =
            Phase::Framing { raw: raw.clone(), encryption: encryption.clone(), last: epoch };
        segment.unchecked_sectors = !self.ephemeral && self.sector_in_place;
        debug_assert!(
            segment.live > 0 || footer.contents.runs().next().is_none(),
            "{number:?} names runs, holding none"
        );
        let len = if segment.live > 0 || segment.writers > 0 { segment.len } else { 0 };
        // Written to in place, its framing would change what the frame says of it.
        let quiet = segment.writers == 0;
        Unframed {
            number,
            raw,
            encryption,
            len,
            footer,
            quiet,
            keys: self.keys.clone(),
            ephemeral: self.ephemeral || self.sector_in_place,
        }
    }

    /// cladefs: the open segment, full, takes no more writes, which go to the next, opened in `dir`
    /// after commit `epoch`, the last: it waits for the next commit, which seals what is one run in
    /// it there, and closes it ([`Phase::Full`], TASK-92.41). Writes in progress in it go on, and
    /// reads read it from its raw file. A guest writing more than a segment between commits had
    /// each segment it filled set aside, holding no commit, or closed, holding some, and the commit
    /// copy out of them every extent written since, each into a file of its own past the open
    /// segment's room: what it wrote written twice, its daemon writing some 2.3 times what its
    /// guests did (TASK-79.2, TASK-310). Nothing changes if it fails.
    pub fn fill<D: Dir<File = F>>(&mut self, dir: &D, epoch: u64) -> Result<(), Error> {
        // cladefs: keep at most `FULL_OPEN_LIMIT` full segments' raw handles open between commits
        // so unbounded writes between commits never exhaust `RLIMIT_NOFILE` (board 12887). Run
        // eviction BEFORE `create_open` so retrying after a transient writeback/EMFILE fault frees
        // a descriptor before opening the next segment, scan only `full_open` so eviction stays
        // O(1) on healthy disks (board 15159, review 949 #5461/#5463), and never evict a segment
        // with outstanding write reservations (`writers > 0`) so a writer dropping its clone is
        // never the last handle triggering `Shared::closed()` on ENOSPC (review 952 #5475).
        if self.full_open.len() >= FULL_OPEN_LIMIT {
            let excess = self.full_open.len() + 1 - FULL_OPEN_LIMIT;
            let candidates: Vec<SegmentId> = self
                .full_open
                .iter()
                .copied()
                .filter(|id| self.tracked.get(id).is_none_or(|s| s.writers == 0))
                .take(excess)
                .collect();
            for evict in candidates {
                if let Some(segment) = self.tracked.get_mut(&evict)
                    && let Phase::Full { raw, .. } = &mut segment.phase
                    && let Some(handle) = raw.as_ref()
                {
                    debug_assert_eq!(segment.writers, 0);
                    match handle.file().write_back(0, u64::MAX) {
                        Ok(()) => {
                            *raw = None;
                            self.full_open.remove(&evict);
                        }
                        Err(err) => {
                            log::warn!(
                                "extent store: keeping full segment {evict:?} raw handle open \
                                 after write-back error: {err}"
                            );
                        }
                    }
                } else {
                    self.full_open.remove(&evict);
                }
            }
        }
        let number = self.open;
        let next = SegmentId { number: number.number + 1, ..number };
        let (dek, key) = self.keys.try_encrypting()?;
        let phase = create_open(dir, next, (&dek, key))?;
        let window = std::mem::replace(&mut self.window, Window::starting(number.cell, epoch + 1));
        let segment = self.tracked.get_mut(&number).unwrap();
        let Phase::Open { raw, .. } = &segment.phase else {
            unreachable!("the open segment is open")
        };
        let full_encryption = raw.encryption().clone();
        segment.phase = Phase::Full { raw: Some(raw.clone()), encryption: full_encryption, window };
        self.full.push(number);
        self.full_open.insert(number);
        self.tracked.insert(next, Segment::new(phase, 0));
        self.open = next;
        self.committed_len = 0;
        self.opened = ClockInstant::now();
        self.last_written = None;
        Ok(())
    }

    /// cladefs: segment `number`, closed and being framed, is in `framed` from now on, and read
    /// there: its raw file goes ([`Segments::retire`]), or stays, written back, if `raw_stays`.
    pub fn framed(&mut self, number: SegmentId, framed: Arc<Framed<F>>, raw_stays: bool) {
        let ephemeral = self.ephemeral;
        let raw = self.change(number, |segment| {
            let Phase::Framing { raw, encryption, last } =
                std::mem::replace(&mut segment.phase, Phase::Closed)
            else {
                unreachable!("{number:?}, framed, was being framed")
            };
            segment.size = framed.size();
            if ephemeral {
                segment.acknowledged = Some(None);
            }
            Raw { last, encryption, file: raw.filter(|_| !raw_stays) }
        });
        self.files.insert(number, framed);
        self.raw.insert(number, raw);
        self.framing.remove(&number);
        let waited = self.punches_unframed.remove(&number).unwrap_or_default();
        self.punches.extend(waited.into_iter().map(|(offset, len)| (number, offset, len)));
    }

    /// Whether segment `number`'s raw file, once it is framed, stays for records of commits past
    /// `recorded` ([`Segments::retire`]).
    pub fn raw_stays(&self, number: SegmentId, recorded: Option<u64>) -> bool {
        let Some(Phase::Framing { last, .. }) = self.tracked.get(&number).map(|of| &of.phase)
        else {
            return false;
        };
        recorded.is_some_and(|recorded| *last > recorded)
    }

    /// The segments framed whose raw files go now, with those open, to be closed once removed, so
    /// that none of their pages is written back: of no commit past `recorded`, the last a record
    /// was made of, or any, if none is made.
    pub fn retire(&mut self, recorded: Option<u64>) -> Vec<(SegmentId, Option<Arc<RawFile<F>>>)> {
        let goes = |raw: &Raw<F>| recorded.is_none_or(|recorded| raw.last <= recorded);
        let gone = self.raw.extract_if(.., |_, raw| goes(raw));
        gone.map(|(number, raw)| (number, raw.file)).collect()
    }

    /// cladefs: segment `number`'s framed file, which the uploader uploads (`local-punch`
    /// sector-framed segments' too, whose `source()` intentionally returns `Source::Raw` for
    /// sector-by-sector reads; board 17310).
    pub fn framed_file<D: Dir<File = F>>(
        &mut self,
        dir: &D,
        number: SegmentId,
    ) -> Result<Arc<Framed<F>>, Error> {
        let segment = self.tracked.get(&number).ok_or_else(|| anyhow!("no segment {number:?}"))?;
        match &segment.phase {
            Phase::Closed => {
                if let Some(framed) = self.files.get(number) {
                    return Ok(framed);
                }
                let path = segment_path(number);
                let keys = self.keys.of(number.cell);
                let framed = Arc::new(Framed::open(
                    dir.open(&path, true)?,
                    &path,
                    &keys,
                    crate::framed::unpacked_for(dir.host()),
                )?);
                Ok(self.files.insert(number, framed))
            }
            _ => bail!("{number:?} is not framed"),
        }
    }

    /// cladefs: segment `number`'s framing failed, for `error`, which failed the cell: it is read
    /// from its raw file, which stays.
    pub fn framing_failed(&mut self, number: SegmentId, error: String) {
        let segment = self.tracked.get_mut(&number).expect("a segment being framed is tracked");
        let Phase::Framing { raw, encryption, .. } =
            std::mem::replace(&mut segment.phase, Phase::Closed)
        else {
            unreachable!("{number:?}, whose framing failed, was being framed")
        };
        segment.phase = Phase::Failed { raw, encryption, error };
        self.framing.remove(&number);
    }

    /// cladefs: segment `number`, closed, is being framed from now on, by a framing that ends
    /// itself ([`Segments::framed`], [`Segments::framing_failed`]).
    pub fn framing_begun(&mut self, number: SegmentId) {
        debug_assert!(self.is_framing(number), "{number:?}, being framed, was closed");
        self.framing.insert(number);
    }

    /// cladefs: where segment `number` stands for a commit sealing the extents in it, for why it
    /// copies them ([`crate::seals`], TASK-92.41).
    pub fn standing(&self, number: SegmentId) -> crate::seals::Standing {
        use crate::seals::Standing;
        match self.tracked.get(&number).map(|segment| &segment.phase) {
            _ if number == self.open => Standing::Open,
            Some(Phase::Full { .. }) => Standing::Full,
            Some(Phase::Framing { .. } | Phase::Failed { .. }) => Standing::Framing,
            Some(Phase::Open { .. } | Phase::Closed) | None => Standing::Closed,
        }
    }

    /// cladefs: whether segment `number` is being framed.
    pub fn is_framing(&self, number: SegmentId) -> bool {
        matches!(self.tracked.get(&number), Some(Segment { phase: Phase::Framing { .. }, .. }))
    }

    /// Whether segment `number` is framed, read from its framed file.
    pub fn is_framed(&self, number: SegmentId) -> bool {
        matches!(self.tracked.get(&number), Some(Segment { phase: Phase::Closed, .. }))
    }

    /// cladefs: why segment `number`'s framing failed, if it did.
    pub fn framing_failure(&self, number: SegmentId) -> Option<&str> {
        match self.tracked.get(&number) {
            Some(Segment { phase: Phase::Failed { error, .. }, .. }) => Some(error),
            _ => None,
        }
    }

    /// cladefs: the segments whose framings are running.
    pub fn framings(&self) -> &BTreeSet<SegmentId> {
        &self.framing
    }

    /// The file of segment `number`, opened in `dir` if it isn't: the raw file of the open segment,
    /// or of one filled or being framed; a closed one's framed file (or, for an ephemeral cell, a
    /// sector-by-sector [`Source::Raw`] view over the closed `Encryption::Sectors` file so
    /// punching freed 4 KiB sectors never invalidates 1 MiB part tags; board 6905).
    pub fn source<D: Dir<File = F>>(
        &mut self,
        dir: &D,
        number: SegmentId,
    ) -> Result<Source<F>, Error> {
        let segment = self.tracked.get(&number).ok_or_else(|| anyhow!("no segment {number:?}"))?;
        match &segment.phase {
            Phase::Open { raw, .. }
            | Phase::Full { raw: Some(raw), .. }
            | Phase::Framing { raw: Some(raw), .. }
            | Phase::Failed { raw: Some(raw), .. } => {
                return Ok(Source::Raw(raw.clone()));
            }
            Phase::Full { encryption, .. }
            | Phase::Framing { encryption, .. }
            | Phase::Failed { encryption, .. } => {
                let path = open_segment_path(number);
                let file = dir.open(&path, true).with_context(|| format!("opening {path}"))?;
                return Ok(Source::Raw(Arc::new(RawFile::new(file, encryption.clone()))));
            }
            Phase::Closed => {}
        }
        let framed = match self.files.get(number) {
            Some(framed) => framed,
            None => {
                let path = segment_path(number);
                let keys = self.keys.of(number.cell);
                let framed = Arc::new(Framed::open(
                    dir.open(&path, true)?,
                    &path,
                    &keys,
                    crate::framed::unpacked_for(dir.host()),
                )?);
                self.files.insert(number, framed)
            }
        };
        if self.ephemeral {
            let extent_frame::Encryption::Sectors { key, salt } = framed.parts.frame.encryption
            else {
                bail!("ephemeral segment {number:?} is not sector-encrypted");
            };
            let keys = self.keys.of(number.cell);
            let dek = keys
                .dek(key)
                .ok_or_else(|| anyhow!("no key {key:?} for sector-encrypted segment {number:?}"))?;
            let encryption = Arc::new(RawEncryption::of(dek, key, salt));
            return Ok(Source::Raw(Arc::new(RawFile::from_arc(framed.file.clone(), encryption))));
        }
        Ok(Source::Framed(framed))
    }

    /// Pure in-memory lookup of closed segment `number`'s open file handle (no disk I/O under
    /// the cell mutex): returns `None` if not tracked/closed, `Some(Some(file))` if already open
    /// in `self.files`, or `Some(None)` if closed on disk and needs opening outside the lock.
    pub fn closed_file_cached(&mut self, number: SegmentId) -> Option<Option<Arc<F>>> {
        if !matches!(self.tracked.get(&number).map(|s| &s.phase), Some(Phase::Closed)) {
            return None;
        }
        Some(self.files.get(number).map(|framed| framed.file.clone()))
    }

    /// cladefs: the underlying file of closed segment `number`, if it is tracked and closed: what
    /// an ephemeral cell punches freed runs out of (board 6905). Failing if it can't be opened,
    /// never taken for one there is none of (board 6908).
    pub fn closed_file<D: Dir<File = F>>(
        &mut self,
        dir: &D,
        number: SegmentId,
    ) -> Result<Option<Arc<F>>, Error> {
        if !matches!(self.tracked.get(&number).map(|s| &s.phase), Some(Phase::Closed)) {
            return Ok(None);
        }
        if let Some(framed) = self.files.get(number) {
            return Ok(Some(framed.file.clone()));
        }
        let path = segment_path(number);
        let keys = self.keys.of(number.cell);
        let file = dir.open(&path, true).with_context(|| format!("opening {path}"))?;
        let framed =
            Arc::new(Framed::open(file, &path, &keys, crate::framed::unpacked_for(dir.host()))?);
        Ok(Some(self.files.insert(number, framed).file.clone()))
    }

    /// Lets go of the segments no extent's data is in any more, closed and acknowledged in the
    /// bucket, or an ephemeral cell's, which no write is in progress in, and returns them.
    pub fn reap(&mut self) -> Vec<Reaped> {
        let dead: Vec<SegmentId> = self.empty.iter().copied().collect();
        let mut reaped = Vec::with_capacity(dead.len());
        for number in dead {
            self.empty.remove(&number);
            self.punched.remove(&number);
            let segment = self.tracked.remove(&number).unwrap();
            self.files.remove(number);
            let key = segment.acknowledged.expect("a segment reaped is acknowledged");
            reaped.push((number, key));
        }
        reaped
    }

    /// What the segments take: how many there are, the bytes of their data, of extents' data, and
    /// of their files; none of what the extents stored on their own take.
    pub fn usage(&self) -> Usage {
        let all = || self.tracked.values();
        Usage {
            segments: all().count() as u64,
            segment_bytes: all().map(|segment| segment.len).sum(),
            live_bytes: all().map(|segment| segment.live).sum(),
            own_bytes: 0,
            disk_bytes: all().map(|segment| segment.size).sum(),
            kept_bytes: 0,
        }
    }

    /// cladefs: panics unless what it counts of the segments it tracks is what `recount` says they
    /// hold, as the cell holds them; and it tracks every segment the cell holds extents in
    /// (TASK-160.16).
    #[cfg(any(test, feature = "audit"))]
    pub fn audit(&self, recount: &Recount) {
        let none = (Vec::new(), BTreeSet::new());
        for (number, segment) in &self.tracked {
            let (pieces, sealed) = recount.held.get(number).unwrap_or(&none);
            assert_eq!(self.empty.contains(number), segment.is_empty(), "{number:?}, empty");
            segment.audit(*number, pieces, sealed);
        }
        assert!(self.empty.iter().all(|number| self.tracked.contains_key(number)));
        for number in recount.held.keys() {
            assert!(self.tracked.contains_key(number), "{number:?}, held, untracked");
        }
    }
}

/// cladefs: what each segment holds, recounted from what the cell holds, for [`Segments::audit`]
/// (TASK-160.16): the pieces of extents' data in it, of the extents the cell holds, open or
/// sealed, and of those it keeps, freed; and the extents sealed in it.
#[cfg(any(test, feature = "audit"))]
#[derive(Default)]
pub(crate) struct Recount {
    held: BTreeMap<SegmentId, (Vec<Piece>, BTreeSet<ExtentId>)>,
}

#[cfg(any(test, feature = "audit"))]
use crate::layout::Extent;

#[cfg(any(test, feature = "audit"))]
impl Recount {
    /// The cell holds `extent` as `entry` says, sealed if `sealed`, or open.
    pub fn holds(&mut self, extent: ExtentId, entry: &Extent, sealed: bool) {
        let Data::Pieces(pieces) = &entry.data else { return };
        for piece in pieces {
            let (held, seated) = self.held.entry(piece.segment).or_default();
            held.push(*piece);
            if sealed {
                seated.insert(extent);
            }
        }
    }

    /// The cell holds an open `Packing::Own` overlay piece in segments until seal or free
    /// (board 15552).
    pub fn hold_open_piece(&mut self, piece: Piece) {
        self.held.entry(piece.segment).or_default().0.push(piece);
    }

    /// The cell keeps `entry`'s data, freed.
    pub fn keeps(&mut self, entry: &Extent) {
        let Data::Pieces(pieces) = &entry.data else { return };
        for piece in pieces {
            self.held.entry(piece.segment).or_default().0.push(*piece);
        }
    }
}

/// cladefs: a segment just closed, whose data is yet to be framed, with `footer`
/// ([`Unframed::frame_as`]): off the commit that closed it, on a thread of its own, whose framing
/// ends itself (TASK-153.8).
pub(crate) struct Unframed<F> {
    number: SegmentId,
    raw: Option<Arc<RawFile<F>>>,
    encryption: Arc<RawEncryption>,
    len: u64,
    pub footer: Footer,
    /// cladefs: whether no write was in progress in it as it closed, none to come: what framing it
    /// in place needs, which leaves its data where it is (TASK-310).
    quiet: bool,
    /// cladefs: the cell's keys, whose newest DEK of its cell it is encrypted under, if any
    /// (TASK-411.3).
    keys: Arc<Ring>,
    /// cladefs: whether this segment belongs to an ephemeral cell, which always frames in place
    /// as `Encryption::Sectors` so freed sectors can be punched in place (board 6905).
    ephemeral: bool,
}

impl<F: File> Unframed<F> {
    /// The segment.
    pub fn number(&self) -> SegmentId {
        self.number
    }

    /// cladefs: the bytes of its data, framed.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Frames it in its framed file in `dir`, under a name of its own until it is whole
    /// ([`framing_path`]), and returns that, written back, so that its handle may go (TASK-401);
    /// and its raw file too, if `raw_stays` for the records of the commits in it
    /// ([`Segments::recording`]). `ahead`, what looks ahead at its parts took, by part, as it
    /// filled ([`Segments::take_seen`], TASK-400).
    pub fn frame_as<D: Dir<File = F>>(
        &self,
        dir: &D,
        ahead: Vec<Option<Looked>>,
        (bucket_format, raw_stays): (u32, bool),
    ) -> Result<Arc<Framed<F>>, Error> {
        // cladefs: timed, phase by phase (TASK-165.9), with its waits to run (TASK-336).
        let mut timing = Timing::since(Instant::now());
        let footer = bucket_cell::layout::encode_segment_footer_as(&self.footer, bucket_format);
        let (path, raw_path) = (framing_path(self.number), open_segment_path(self.number));
        let raw_file = match &self.raw {
            Some(raw) => raw.clone(),
            None => Arc::new(RawFile::new(
                dir.open(&raw_path, true).with_context(|| format!("opening {raw_path}"))?,
                self.encryption.clone(),
            )),
        };
        let raw = (raw_path.as_str(), &raw_file);
        let data = (self.len, self.quiet, self.ephemeral, ahead);
        let (dek, key) = self.keys.try_encrypting()?;
        let (framed, how) =
            match frame_segment(dir, &path, raw, data, (&footer, (&dek, key)), &mut timing) {
                Ok(done) => done,
                Err(err) => {
                    // Remove any partial framing file so a retry never hits EEXIST (board 15015).
                    let _ = dir.remove(&path);
                    return Err(err);
                }
            };
        if raw_stays && !Arc::ptr_eq(&framed.file, raw_file.file()) {
            write_back_by_pieces(&**raw_file.file())?;
        }
        write_back_by_pieces(&*framed.file)?;
        // Its size checked, as an unaligned direct write whose `set_len` failed pads it (review 257
        // #1404).
        let (actual, expected) = (framed.file.size()?, framed.size());
        ensure!(
            actual == expected,
            "framed segment {:?} is {actual} bytes, not {expected}",
            self.number
        );
        let named = segment_path(self.number);
        dir.rename(&path, &named).with_context(|| format!("renaming {path} {named}"))?;
        timing.took(framing_phase::BACK);
        timings::framed(self.number, how, timing.end());
        Ok(framed)
    }
}

/// cladefs: writes `file`, a framed file, back to the host's disk a piece of [`WRITTEN_BACK`] bytes
/// at a time, waiting for each: what of it is written back already, an in-place framing's raw data,
/// the guest's writes wrote back, it waits for no more.
fn write_back_by_pieces<F: File>(file: &F) -> io::Result<()> {
    let size = file.size()?;
    for at in (0..size).step_by(WRITTEN_BACK as usize) {
        file.write_back(at, (size - at).min(WRITTEN_BACK))?;
    }
    Ok(())
}

/// cladefs: the bytes written to the open segment since the last commit from which the guest is
/// filling it ([`Segments::filling`]): a bulk write's, not a journal's or a database's between its
/// commits.
pub(crate) const FILLING: u64 = 8 << 20;

/// cladefs: total bytes already in the open segment from which active writes across frequent
/// commits count as filling ([`Segments::filling`], hotbed question 534): well above a journal's
/// or database's tiny commits so those still close on the uploader's interval, while keeping
/// commit-heavy bulk writes (e.g. git clones, builds, FUSE provisioning) open to fill a segment.
pub(crate) const FILLING_BURST: u64 = 1 << 20;

/// cladefs: how recently the open segment must have received a write for an active burst
/// ([`FILLING_BURST`]) to hold off an interval close ([`Segments::filling`]).
pub(crate) const FILLING_ACTIVE: Duration = Duration::from_secs(2);

/// cladefs: the bytes of the open segment's raw file whose writing back begins at once, written
/// ([`Segments::write_behind`], TASK-221).
pub(crate) const WRITE_BEHIND: u64 = 1 << 20;

/// cladefs: the most bytes of the open segment's raw file whose writing back began that its writes
/// go on past, not waiting for it ([`Segments::write_behind`]): a guest's burst outruns the host's
/// disk, and its pages not yet written back are the daemon's memory. Waiting, its writes go on as
/// fast as the disk takes them (TASK-221).
pub(crate) const WRITTEN_BEHIND_MOST: u64 = 8 << 20;

/// cladefs: what of the open segment's raw file to write back, a write to it done
/// ([`Segments::write_behind`]): a range to begin writing back, and one to wait for, if any.
pub(crate) struct Behind<F> {
    pub raw: Arc<F>,
    pub begin: (u64, u64),
    pub wait: Option<(u64, u64)>,
}

/// cladefs: the bytes of a framed file written back at a time, waiting for each
/// ([`File::write_back`]): what the disk's other writers wait behind at most.
pub(crate) const WRITTEN_BACK: u64 = 1 << 20;

/// cladefs: what a segment's looks ahead at its parts took as it filled, for its framing, which
/// reads them no more if it frames the segment in place, or holds them packed (TASK-400): of each
/// part, the bytes of it written, each by a write ended or an append, and once all are, what a look
/// at it took, if one did; and the look at all of those seen, which says whether the segment will
/// be framed in place, as its framing's does ([`Look::saves_little`]).
#[derive(Default)]
struct Ahead {
    written: Vec<u64>,
    looked: Vec<Option<Looked>>,
    look: Look,
}

impl Ahead {
    /// The `len` bytes at `at` are written: the parts this made whole, all their bytes written. A
    /// segment's writes write each of its bytes once, its reservations never overlapping, nor its
    /// appends.
    fn ended(&mut self, at: u64, len: u64) -> impl Iterator<Item = u64> + use<> {
        let (end, mut whole) = (at + len, Vec::new());
        for part in at / PART..end.div_ceil(PART) {
            let (from, to) = (at.max(part * PART), end.min((part + 1) * PART));
            let part_at = part as usize;
            if self.written.len() <= part_at {
                self.written.resize(part_at + 1, 0);
            }
            self.written[part_at] += to - from;
            debug_assert!(self.written[part_at] <= PART, "part {part} written twice");
            if self.written[part_at] == PART {
                whole.push(part);
            }
        }
        whole.into_iter()
    }

    /// A look at part `part` saw `seen`, and packed it, `held`, if it did. Once the parts seen
    /// say the segment will be framed in place, it holds none of them packed: its framing reads
    /// them not, nor any part, but for those not seen ahead.
    fn saw(&mut self, part: u64, seen: Seen, held: Option<Hold>) {
        let part = part as usize;
        if self.looked.len() <= part {
            self.looked.resize_with(part + 1, || None);
        }
        self.look = self.look.plus(seen.look);
        let held = match self.look.saves_little() {
            true => {
                self.looked.iter_mut().flatten().for_each(|looked| looked.held = None);
                None
            }
            false => held,
        };
        self.looked[part] = Some(Looked { seen, held });
    }
}

/// cladefs: frames the `len` bytes of a closed segment's data, which its raw file `raw`, at
/// `raw_path`, holds, with `footer`, into the framed file at `path` in `dir`: counted in
/// [`segment_closes`], and timed in `timing`, reading, compressing and writing (TASK-336); and
/// returns how ([`How`]). In place, if `quiet`, no write in progress in it, and compressing its
/// parts saves less than an eighth of its data ([`framing::IN_PLACE_SAVING`]), each stored raw
/// then, as an object of such parts holds them as they are, where they are: its raw file, its tail
/// appended, is its framed file, by another name ([`Dir::link`]), its data written once, as its
/// guest wrote it (TASK-310). A segment's data was written twice, raw, which the host's disk wrote
/// back as the guest wrote it, and framed: as much again as its guest wrote, the disk's other
/// writers waiting behind it, on a disk VMs share. Or else in a file of its own, as before. Its
/// parts looked at `ahead`, as it filled ([`Segments::take_seen`]), it reads only to frame it in a
/// copy, and not those packed then, held still (TASK-400). cladefs: encrypted, if `encrypting`
/// gives a DEK, its cell's newest: in a copy, its parts compressed and encrypted with AES-GCM
/// (TASK-411.3); in place as in the clear, its raw file, encrypted, AES-256-XTS by sector, the
/// object of its sectors as they are, each part tagged ([`extent_frame::Encryption::Sectors`],
/// TASK-411.23). Framed in a copy, an encrypted segment wrote every byte twice, the guests' writes
/// 1.9 times over on fxfs-guest-sandboxes against 1.16 in the clear. Its parts looked at ahead are
/// seen as stored, and held packed in the clear until its framing encrypts them ([`framing`],
/// TASK-421).
/// Records one completed segment framing in both the process-wide counters and `dir`'s per-host
/// upload metrics (board 17254).
fn record_segment_framing<D: Dir>(dir: &D, started: Instant, in_place: bool, len: u64) {
    let took = started.elapsed();
    SEGMENT_CLOSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SEGMENT_CLOSE_NS.fetch_add(took.as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    if let Some(host) = dir.host() {
        host.upload_metrics.record_segment_framing(took, in_place, len);
    }
}

fn frame_segment<D: Dir>(
    dir: &D,
    path: &str,
    (raw_path, raw): (&str, &Arc<RawFile<D::File>>),
    (len, quiet, ephemeral, ahead): (u64, bool, bool, Vec<Option<Looked>>),
    (footer, encrypting): (&[u8], bucket_cell::layout::EncryptionKey<'_>),
    timing: &mut Timing<{ timings::FRAMING_PHASES.len() }>,
) -> Result<(Arc<Framed<D::File>>, How), Error> {
    let started = Instant::now();
    // cladefs: in place, whole sectors of its raw file, its object their sectors under the raw
    // file's key (TASK-411.23). Ephemeral segments always frame in place as `Encryption::Sectors`
    // without compression so freed 4 KiB sectors can be punched in place (board 6905).
    let sectors = raw.sectors();
    if ephemeral {
        // Only frame in place when the segment has whole sectors of live data and no in-flight
        // writer (`quiet && len > 0 && len.is_multiple_of(SECTOR)`): an empty-live segment may
        // still have stale bytes in `raw` that `frame_in_place` would not truncate, and an
        // in-flight writer would race with hard-linking `raw` (board 6905).
        let in_place = quiet && len > 0 && len.is_multiple_of(SECTOR);
        if in_place {
            let parts = framing::read_raw(&**raw, len, ahead)?;
            let read: u64 =
                parts.iter().filter(|part| part.data.is_some()).map(|part| part.len).sum();
            FRAMING_READ.fetch_add(read, std::sync::atomic::Ordering::Relaxed);
            timing.took(framing_phase::READ);
            let mut packer = extent_frame::Packer::in_place(sectors.clone());
            let raw_parts = parts.iter().zip(0..).map(|(read, part)| {
                debug_assert_eq!(read.seen.part.len, (len - part * PART).min(PART), "part {part}");
                read.seen.part
            });
            packer.push_raw_parts(raw_parts);
            drop(parts);
            let end = packer.end();
            let (tail, parts) = packer.finish_parts(footer);
            timing.took(framing_phase::COMPRESS);
            if let Some(file) = frame_in_place(dir, (raw_path, raw.file()), path, end, &tail)? {
                timing.took(framing_phase::WRITE);
                record_segment_framing(dir, started, true, len);
                return Ok((
                    Arc::new(Framed::new(file, parts, crate::framed::unpacked_for(dir.host()))),
                    How { in_place: true, len, read, held: 0 },
                ));
            }
            // Directory does not support hard-linking: copy exact sector data to a fresh file.
            let file = create_fresh_framing(dir, path)?;
            fail::fail_point!("segments::framing");
            let mut at = 0u64;
            while at < len {
                let take = (len - at).min(PART) as usize;
                let buf = crate::framed::read_aligned(&**raw.file(), at, take)?;
                write_framed(&file, buf.as_slice(), at)?;
                at += take as u64;
            }
            write_framed(&file, &tail, end)?;
            timing.took(framing_phase::WRITE);
            record_segment_framing(dir, started, false, len);
            return Ok((
                Arc::new(Framed::new(
                    Arc::new(file),
                    parts,
                    crate::framed::unpacked_for(dir.host()),
                )),
                How { in_place: false, len, read, held: 0 },
            ));
        }
        let file = create_fresh_framing(dir, path)?;
        fail::fail_point!("segments::framing");
        let mut packer = extent_frame::Packer::in_place(sectors.clone());
        let mut at = 0u64;
        let mut part = 0u64;
        while at < len {
            let take = (len - at).min(PART) as usize;
            let buf = crate::framed::read_aligned(&**raw.file(), at, take)?;
            packer.push_raw_parts([extent_frame::RawPart::of(part, buf.as_slice(), sectors)]);
            write_framed(&file, buf.as_slice(), at)?;
            at += take as u64;
            part += 1;
        }
        FRAMING_READ.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
        timing.took(framing_phase::READ);
        let end = packer.end();
        let (tail, parts) = packer.finish_parts(footer);
        timing.took(framing_phase::COMPRESS);
        write_framed(&file, &tail, end)?;
        timing.took(framing_phase::WRITE);
        record_segment_framing(dir, started, false, len);
        return Ok((
            Arc::new(Framed::new(Arc::new(file), parts, crate::framed::unpacked_for(dir.host()))),
            How { in_place: false, len, read: len, held: 0 },
        ));
    }
    // cladefs: bound concurrent segment framings and zstd packer fan-out under the host's
    // memory governor before allocating part buffers.
    let _framing_permit = dir.host().map(|host| host.framing.acquire(len, dir.concurrent()));
    // cladefs: its parts read, each in a buffer kept for the framings after; checksummed and looked
    // at if it may be framed in place (TASK-336), but for those seen ahead, and those packed then
    // (TASK-400).
    // cladefs: in a copy, its parts encrypted with AES-GCM (TASK-411.2, TASK-411.3).
    let mut packer = extent_frame::Packer::new(encrypting);
    let in_place_maybe = quiet && len > 0 && len.is_multiple_of(SECTOR);
    let mut read_parts = framing::read(&**raw, len, in_place_maybe, ahead)?;
    // cladefs: in place at once if a look at its parts says compressing them saves too little,
    // compressing no more of them: compressing every part to tell was most of what framings took
    // with eight VMs framing at once, up to 0.9 s each; else by them all (TASK-310). The parts
    // packed ahead, held, held no more either way.
    let look = read_parts.iter().fold(Look::default(), |look, part| look.plus(part.seen.look));
    let sampled = in_place_maybe && look.saves_little();
    if !sampled {
        framing::fill(&**raw, len, &mut read_parts)?;
    }
    let bytes = |of: fn(&framing::Read) -> bool| -> u64 {
        read_parts.iter().filter(|part| of(part)).map(|part| part.len).sum()
    };
    let (read, held) = (bytes(|part| part.data.is_some()), bytes(|part| part.packed.is_some()));
    FRAMING_READ.fetch_add(read, std::sync::atomic::Ordering::Relaxed);
    timing.took(framing_phase::READ);
    let mut offsets = Vec::new();
    if !sampled {
        // On threads of their own, whose waits to run count in this one's stead.
        let handing = timing.waits.handing();
        let waited = framing::pack(dir.host().map(Arc::as_ref), &mut read_parts, packer.key());
        timing.waits.handed(handing, waited);
        offsets.reserve(read_parts.len());
        for part in &read_parts {
            let (stored, how) = part.stored();
            offsets.push(packer.record_stored(part.len, stored, how));
        }
    }
    let in_place =
        sampled || (in_place_maybe && packer.end() > len - len / framing::IN_PLACE_SAVING);
    if in_place {
        packer = extent_frame::Packer::in_place(sectors.clone());
        let raw_parts = read_parts.iter().zip(0..).map(|(read, part)| {
            debug_assert_eq!(read.seen.part.len, (len - part * PART).min(PART), "part {part}");
            read.seen.part
        });
        packer.push_raw_parts(raw_parts);
        drop(read_parts);
        read_parts = Vec::new();
    }
    let end = packer.end();
    let (tail, parts) = packer.finish_parts(footer);
    timing.took(framing_phase::COMPRESS);
    let framed = match in_place {
        true => frame_in_place(dir, (raw_path, raw.file()), path, end, &tail)?,
        false => None,
    };
    let how = How { in_place: framed.is_some(), len, read, held };
    let unpacked = crate::framed::unpacked_for(dir.host());
    let framed = match framed {
        Some(file) => Framed::new(file, parts, unpacked),
        None => {
            let file = create_fresh_framing(dir, path)?;
            // Where the framed file is in its directory, not yet written: whole only once its
            // framing ends, which its cell says ([`LocalCell::framing`](crate::LocalCell::framing),
            // TASK-189).
            fail::fail_point!("segments::framing");
            // When an in-place framing fell back because `Dir::link` is unsupported, `tail` is an
            // `Encryption::Sectors` tail covering the raw XTS sectors `0..len` (not `packed`), so
            // copy the raw sectors into the fresh file before writing `tail` (board 14726,
            // board 15273).
            if in_place {
                let mut at = 0u64;
                while at < len {
                    let take = (len - at).min(PART) as usize;
                    let buf = crate::framed::read_aligned(&**raw.file(), at, take)?;
                    write_framed(&file, buf.as_slice(), at)?;
                    at += take as u64;
                }
            } else {
                // Stream each packed part directly to the framed file and drop its buffer as we
                // go, avoiding a second contiguous segment-sized copy in memory.
                let mut cursor = 0u64;
                for (part, offset) in read_parts.into_iter().zip(offsets) {
                    let pad = crate::framing::write_zero_pad(&file, cursor, offset)?;
                    if pad > 0 {
                        crate::written::wrote(crate::written::Kind::Framed, pad);
                    }
                    let (stored, _) = part.stored();
                    write_framed(&file, stored, offset)?;
                    cursor = offset + stored.len() as u64;
                    drop(part);
                }
                debug_assert_eq!(cursor, end);
            }
            write_framed(&file, &tail, end)?;
            Framed::new(Arc::new(file), parts, unpacked)
        }
    };
    timing.took(framing_phase::WRITE);
    record_segment_framing(dir, started, how.in_place, len);
    Ok((Arc::new(framed), how))
}

/// cladefs: how a segment was framed, as its framing's warning says it (TASK-400): in place or in a
/// copy, of how many bytes of data, and how many of them it read, those a look ahead saw not; and
/// how many it took packed ahead, held.
pub(crate) struct How {
    in_place: bool,
    len: u64,
    read: u64,
    held: u64,
}

impl std::fmt::Display for How {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mib = |bytes: u64| bytes as f64 / (1 << 20) as f64;
        let how = if self.in_place { "in place" } else { "in a copy" };
        let (len, read, held) = (mib(self.len), mib(self.read), mib(self.held));
        write!(f, "{how}, {len:.1} MiB, {read:.1} MiB read, {held:.1} MiB held")
    }
}

/// cladefs: writes `bytes` at `offset` in `file`, a segment's framed file, or its tail: counted, as
/// framed ([`crate::written`]).
fn write_framed<F: File>(file: &F, bytes: &[u8], offset: u64) -> io::Result<()> {
    file.write_at(bytes, offset)?;
    crate::written::wrote(crate::written::Kind::Framed, bytes.len());
    Ok(())
}

/// Creates a framing file at `path`, removing any partial leftover from an earlier transient
/// failure whose cleanup unlink failed so retries never hit `EEXIST` (board 15015, review 245).
fn create_fresh_framing<D: Dir>(dir: &D, path: &str) -> io::Result<D::File> {
    match dir.create(path, true) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            dir.remove(path)?;
            dir.create(path, true)
        }
        Err(err) => Err(err),
    }
}

/// Hard-links `raw_path` at framing path `path`, removing any partial leftover on `AlreadyExists`
/// (board 15015, review 245).
fn link_fresh_framing<D: Dir>(dir: &D, raw_path: &str, path: &str) -> io::Result<()> {
    match dir.link(raw_path, path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            dir.remove(path)?;
            dir.link(raw_path, path)
        }
        Err(err) => Err(err),
    }
}

/// cladefs: frames a segment's data, `raw`, its raw file at `raw_path`, its parts stored raw, in
/// place ([`frame_segment`]), the file as it stores them, encrypted or not: `tail` appended at
/// `end`, the end of its data, in the clear as any object's tail is (TASK-411.23); and the file
/// linked at `path`, its framed file's. None if `dir` links no files.
fn frame_in_place<D: Dir>(
    dir: &D,
    (raw_path, raw): (&str, &Arc<D::File>),
    path: &str,
    end: u64,
    tail: &[u8],
) -> Result<Option<Arc<D::File>>, Error> {
    write_framed(&**raw, tail, end)?;
    match link_fresh_framing(dir, raw_path, path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::Unsupported => return Ok(None),
        Err(err) => return Err(Error::new(err).context(format!("linking {raw_path} at {path}"))),
    }
    fail::fail_point!("segments::framing");
    IN_PLACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(Some(raw.clone()))
}

/// What commit `changes` made, as the footer of `segment`, the open segment, names it: the extents
/// it sealed or moved, which the cell holds as of it, `extents`, each in one run of `segment`
/// or in a file of its own, the cell's, by its sequence number; and of its frees, those of
/// extents a commit held, which the cell spent, if its own: so that the footer's readers spend
/// all it frees, as the cell did (TASK-160.15). Those of extents written in it, open, it frees
/// not: no commit held them, nor names them, and the cell writes them again. Those held
/// elsewhere, in the bucket, it names not. The rest of its contents are its caller's. cladefs: and
/// apart, by their segments, the runs of those it sealed in one run of a segment of `full`, filled
/// since the last commit, which it goes on with past them (TASK-92.41).
fn commit_contents(
    (segment, full): (SegmentId, &[SegmentId]),
    changes: &[Change],
    extents: &Extents,
) -> Result<(Contents, BTreeMap<SegmentId, Vec<Run>>), Error> {
    let held = held_frees(changes);
    let (mut touched, mut frees) = (BTreeSet::new(), BTreeSet::new());
    for change in changes {
        match change {
            Change::Write { extent, .. }
            | Change::WriteOwn { extent, .. }
            | Change::Move { extent, .. }
            | Change::MoveOwn { extent } => {
                touched.insert(*extent);
            }
            Change::Free(extent) => {
                touched.remove(extent);
                if held.contains(extent) {
                    frees.insert(*extent);
                }
            }
        }
    }
    let mut contents = Contents { frees: frees.into_iter().collect(), ..Contents::default() };
    let mut continued: BTreeMap<SegmentId, Vec<Run>> = BTreeMap::new();
    for extent in touched {
        let entry = extents.get(&extent).expect("touched and held").into_cow();
        match &entry.data {
            Data::Pieces(pieces) => {
                let [piece] = pieces[..] else { bail!("{extent:?} is not sealed in one run") };
                let run = (extent, piece.offset, entry.len);
                if piece.segment == segment {
                    contents.extents.push(run);
                } else {
                    ensure!(
                        full.contains(&piece.segment),
                        "{extent:?} is sealed in another segment"
                    );
                    continued.entry(piece.segment).or_default().push(run);
                }
            }
            Data::Own => {
                ensure!(extent.cell == segment.cell, "{extent:?} is another cell's");
                contents.own.push((extent.sequence, entry.len));
            }
            Data::Bucket(_) => {}
        }
    }
    Ok((contents, continued))
}

/// cladefs: a run of a segment's data an extent is sealed in: the extent, the run's offset and its
/// length, as footers name them.
type Run = (ExtentId, u64, u64);

/// What the commits since a segment opened made, as its footer says: their contents
/// ([`commit_contents`]) folded, each over those before, so that applying it to the cell's state
/// as of any of those commits gives its state as of the last.
#[derive(Default)]
struct Window {
    /// Its first commit's epoch.
    first: u64,
    /// cladefs: its last commit's tag, if it has one: the commit its footer names (TASK-92.41).
    last: Option<u64>,
    /// The cell whose extents are stored on their own.
    cell: u64,
    /// The extents its commits sealed, which the cell holds as of its last, where they sealed
    /// them: in a run of its segment's data, at an offset, of a length, or on their own, of a
    /// length.
    sealed: BTreeMap<ExtentId, (Option<u64>, u64)>,
    /// Running sum of lengths across `sealed`, kept in sync by [`Window::fold`] so
    /// [`Segments::open_bytes`] is O(1) instead of scanning every sealed extent per commit.
    sealed_bytes: u64,
    /// The extents they freed.
    frees: BTreeSet<ExtentId>,
    /// The root and capacity they set last, if any did.
    root: Option<Vec<u8>>,
    capacity: Option<u64>,
    /// cladefs: the versions cut at their ends (TASK-476).
    versions: Vec<NewVersion>,
    /// cladefs: the runs of the commit its segment's footer goes on with, which the segments after
    /// it end, if any: the last thing it folds (TASK-92.41).
    continued: Option<Continued>,
}

impl Window {
    fn starting(cell: u64, first: u64) -> Self {
        Self { first, cell, ..Self::default() }
    }

    /// Folds `commit`'s contents over those of the commits before it: its frees take out what
    /// they sealed, and are the footer's; what it seals is no free of the footer's, though freed
    /// before, as readers apply its frees after its extents (TASK-79.1).
    fn fold(&mut self, commit: &Contents) {
        for extent in &commit.frees {
            if let Some((_, len)) = self.sealed.remove(extent) {
                self.sealed_bytes -= len;
            }
            self.frees.insert(*extent);
        }
        let own = commit
            .own
            .iter()
            .map(|&(sequence, len)| (ExtentId::new(self.cell, sequence), (None, len)));
        let runs =
            commit.extents.iter().map(|&(extent, offset, len)| (extent, (Some(offset), len)));
        for (extent, sealed) in runs.chain(own) {
            self.frees.remove(&extent);
            if let Some((_, before)) = self.sealed.insert(extent, sealed) {
                self.sealed_bytes -= before;
            }
            self.sealed_bytes += sealed.1;
        }
        if commit.root.is_some() {
            self.root.clone_from(&commit.root);
        }
        if commit.capacity.is_some() {
            self.capacity = commit.capacity;
        }
        self.versions.extend_from_slice(&commit.versions);
        if let Some(&last) = commit.commits.last() {
            self.last = Some(last);
        }
        if let Some(continued) = &commit.continued {
            debug_assert!(self.continued.is_none(), "a segment goes on with two commits");
            self.continued = Some(continued.clone());
        }
    }

    /// The footer's contents, of `commits`, naming `next_sequence`.
    fn contents(self, commits: Vec<u64>, next_sequence: u64) -> Contents {
        let (mut extents, mut own) = (Vec::new(), Vec::new());
        for (extent, (offset, len)) in self.sealed {
            match offset {
                Some(offset) => extents.push((extent, offset, len)),
                None => own.push((extent.sequence, len)),
            }
        }
        Contents {
            commits,
            extents,
            own,
            frees: self.frees.into_iter().collect(),
            root: self.root,
            next_sequence,
            capacity: self.capacity,
            continued: self.continued,
            versions: self.versions,
        }
    }
}

/// cladefs: the phase of a new open segment, `segment`, its raw file made in `dir`.
fn create_open<D: Dir>(
    dir: &D,
    segment: SegmentId,
    encrypting: bucket_cell::layout::EncryptionKey<'_>,
) -> Result<Phase<D::File>, Error> {
    let path = open_segment_path(segment);
    let file = match dir.create(&path, true) {
        Ok(file) => file,
        // An earlier rotation attempt created the inode before metadata/cache initialization
        // failed transiently (board 15015, review 245): remove the empty leftover and recreate.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            dir.remove(&path)?;
            dir.create(&path, true)?
        }
        Err(err) => return Err(err.into()),
    };
    // cladefs: encrypted, as every cell is, under its cell's newest DEK, from a salt of its own
    // (TASK-411.5).
    let (dek, key) = encrypting;
    Ok(Phase::Open { raw: Arc::new(RawFile::new(file, Arc::new(RawEncryption::new(dek, key)))) })
}

/// The cell's epoch of the last commit of the segment whose footer is `footer`. cladefs: the one it
/// goes on with, if any, past those it ends, its data that commit's too: it uploads once that
/// commit is durable, and is acknowledged once it is (TASK-92.41).
pub(crate) fn footer_last(footer: &Footer) -> u64 {
    let contents = &footer.contents;
    let continued = contents.continued.as_ref().map(|continued| continued.commit);
    continued.or(contents.commits.last().copied()).map_or(0, epoch_of)
}

/// The footer of a closed segment, `bytes`: none if the segment closed with none.
pub(crate) fn segment_footer(bytes: &[u8]) -> Result<Option<Footer>, Error> {
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(Footer::decode(bytes, bucket_cell::layout::FORMAT).context("a segment's footer")?))
}

/// cladefs: the segments this process's cells closed, and the nanoseconds closing them took.
static SEGMENT_CLOSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
// The process's count, every simulated host's together, as a process's metrics are.
static SEGMENT_CLOSE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// cladefs: of those, the segments framed in place ([`frame_in_place`], TASK-310).
// The process's count, every simulated host's together, as a process's metrics are.
static IN_PLACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// cladefs: the bytes of segments' data their framings read (TASK-400).
// The process's count, every simulated host's together, as a process's metrics are.
static FRAMING_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// cladefs: the bytes of segments' data this process's cells' framings read since it started, and
/// the bytes looks ahead at their parts read as they filled, which framings in place read no more
/// (TASK-400).
pub fn framing_reads() -> (u64, u64) {
    let read = FRAMING_READ.load(std::sync::atomic::Ordering::Relaxed);
    (read, framing::seen_ahead())
}

/// cladefs: how many segments this process's cells framed in place since it started, none of their
/// parts compressing, their data written once (TASK-310).
pub fn segments_framed_in_place() -> u64 {
    IN_PLACE.load(std::sync::atomic::Ordering::Relaxed)
}

/// cladefs: the commits this process's cells made that spanned segments, closing segments filled
/// since the commit before ([`Segments::close_full`], TASK-92.41).
static SPANNING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// cladefs: how many commits this process's cells made since it started that spanned segments
/// (TASK-92.41): what tests of random workloads count, to see that they make such commits.
pub fn commits_spanning_segments() -> u64 {
    SPANNING.load(std::sync::atomic::Ordering::Relaxed)
}

/// cladefs: how many segments this process's cells closed since it started, and the nanoseconds
/// framing them took: their data read, framed and written, off the commits that closed them, and
/// off the cell's locks for those closed between commits
/// ([`LocalCell::close_now`](crate::LocalCell::close_now)'s).
pub fn segment_closes() -> (u64, u64) {
    let load =
        |count: &std::sync::atomic::AtomicU64| count.load(std::sync::atomic::Ordering::Relaxed);
    (load(&SEGMENT_CLOSES), load(&SEGMENT_CLOSE_NS))
}
