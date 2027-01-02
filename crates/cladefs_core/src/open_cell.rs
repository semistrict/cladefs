// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! An extent store for a guest's own filesystem, Fxfs in its kernel: what a VMM's virtio
//! extent-store device serves (backlog doc-4), through the extent daemon (`crate::cladefsd`).
//!
//! An [`OpenCell`] is an image (`crates/local_cell`) whose extents the guest writes, reads and
//! frees by ID. Its I/O copies between the image's files and guest memory, and blocks the calling
//! thread: a device's queue threads call it. Each user of a cell has one of its own, of the one cell
//! in memory ([`LiveCell`]), which stays as a guest goes and comes back.
//!
//! Sealed extents are cached in physical memory (`crate::cache`), keyed by extent ID, which every
//! open cell and window in the process shares: each a table of its pages, which are read in from
//! the open cell as they are first read or mapped, and evicted as memory runs out. Windows map them
//! read-only: one copy of each page, whichever open cell or fork maps it, as an extent never
//! changes once sealed, its ID its cell's to write once, which the open cell keeps to (TASK-79.6).
//! Its pages are read from any of the open cells that asked for it, open still, that hold it
//! (TASK-79.7). Reads of sealed extents read it too (TASK-32): the guest's filesystem reads its
//! metadata, which it maps not, so a fork reads what its base's other forks read before from
//! memory, not the open cell. Reads of open extents go to the open cell. The
//! open cell's files bypass the host's page cache.
//!
//! cladefs: windows map sealed extents and zeros alone, read-only (backlog doc-13): an open extent
//! is written only by `WRITE`, and a `MAP` of one fails (`EPERM`). A writer's window copies on
//! write: a write to a page gives the window a private copy of it (`crate::dax`), which no extent
//! names, so that no commit changes anything in a window.

mod opening;
#[cfg(test)]
mod tests;

pub use opening::{ArenaChoice, InspectedCell, Opening};

use crate::cache::{CachedExtent, CachedIn};
use crate::cell_dir;
use crate::dax::{Dax, DaxMapping, DaxWindow, SecondStage, Source, WindowChangeKind};
use crate::error::{Errno, Error, Result};
use crate::halt::{CellRwLock, Halt};
use crate::host_cell;
#[cfg(not(madsim))]
use crate::host_cell::CellOf;
use crate::memory::{VolatileSlice, VolatileSliceMut, gather, scatter};
use crate::pages::ArenaId;
use crate::stats::{self, Counter};
use crate::window_slot::WindowSlot;
use bucket_cell::cell::Kind;
use bucket_cell::layout::CellId;
use bucket_cell::trace;
use extent_device::{ExtentId, NoExtent, OtherCell, SealedExtent};
use local_cell::{
    HostDir, LocalCell, NoSpace, NotQuiescent, SpentExtent, TooLong, TooSmall, Unaligned,
    Unsectored,
};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

mod commits;
mod forks;
mod last_commits;
pub use last_commits::{FLUSH_RETRY_FIRST, FLUSH_RETRY_MOST};
mod live;
mod offering;
mod versions;
mod window;

pub use commits::*;
pub use live::LiveCell;
#[cfg(any(test, feature = "testing"))]
pub use live::unclosed_drops;
use live::{Admitted, Parts};
pub use offering::{OfferedCell, UntoldOffer};
pub use versions::*;
pub use window::*;

/// What an open cell holds, as doc-4's `INFO` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtentInfo {
    /// The most bytes the open cell's extents may hold.
    pub capacity: u64,
    /// The bytes its extents hold.
    pub used: u64,
    /// The bytes it can still take.
    pub available: u64,
    /// One more than the highest sequence number of the extents the cell holds, as of
    /// its opening, and of those written since: where fxfs looks for orphans below. A number
    /// freed past it is minted no more, its writer minting from [`Info::sequence_floor`]
    /// (TASK-165.9).
    pub next_sequence: u64,
    /// cladefs: the lowest sequence number the guest may mint from: its writer's range's start,
    /// with an uploader (doc-7, The head), past which the open cell need hold nothing.
    pub sequence_floor: u64,
}

/// cladefs: what a cell holds, and whose it is: the bytes its extents hold (TASK-49), what
/// billing an open cell alone charges it and what it shares with the cells it was forked from; and
/// how many extents they are (TASK-454), which what an open cell holds in memory grows with
/// (TASK-443.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellHolding {
    /// The bytes its extents hold.
    pub bytes: Whose,
    /// How many extents it holds.
    pub extents: Whose,
}

/// cladefs: a count of what an open cell holds ([`CellHolding`]), split by whose it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Whose {
    /// Of the extents its cell wrote.
    pub own: u64,
    /// Of the extents it inherited from the cells it was forked from, which may still share
    /// them.
    pub inherited: u64,
}

/// cladefs: what an open cell opened is: who writes it, and whether every tenant reads it. It says
/// what may be done to it, which each of its methods that changes it checks, rather than each
/// caller (TASK-160.10). Fixed once it is open, with its uploader, which says whether it is a
/// version, as the extent daemon has it before anything asks it to do anything (`cladefsd::cells`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellAccess {
    /// Who writes it.
    pub role: CellRole,
    /// Whether its cell is public ([`LiveCell::make_public`]): a base every tenant's VM
    /// processes fork, its pages the default arena's, which each holds. As its directory said as
    /// it opened, which fails if it can't be read: an open cell made public is so to those opened
    /// since.
    pub public: bool,
}

/// cladefs: who writes an open cell ([`CellAccess`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellRole {
    /// Its writer: a guest's filesystem, or the work on it of whatever opened it.
    Writer,
    /// None: it is a version (doc-7, Versions), the name of a state, which any number of hosts read
    /// and fork at once.
    Version,
}

impl CellAccess {
    /// `Ok` if what the open cell holds may change: its extents and commits, which only its
    /// writer's do, and of no public base. A version refuses with `EROFS`; a
    /// public base with `EPERM`, as what changed would be every tenant's that forks it (TASK-43).
    pub fn may_write(self) -> Result<()> {
        match self {
            Self { public: true, .. } => Err(Errno::EPERM),
            Self { role: CellRole::Version, .. } => Err(Errno::EROFS),
            Self { role: CellRole::Writer, public: false } => Ok(()),
        }
    }

    /// `Ok` if the open cell's capacity may change, its writer's alone: `EROFS` for a version,
    /// whose forks take it as it is. A public base's grows, as no fork it made
    /// shares it.
    pub fn may_resize(self) -> Result<()> {
        match self.role {
            CellRole::Writer => Ok(()),
            CellRole::Version => Err(Errno::EROFS),
        }
    }

    /// `Ok` if the open cell may mutate its versions (`make_version`, `drop_versions`,
    /// `share_version`): its writer's alone; `EROFS` for a kept version store (board 5554).
    pub fn may_version(self) -> Result<()> {
        match self.role {
            CellRole::Writer => Ok(()),
            CellRole::Version => Err(Errno::EROFS),
        }
    }

    /// `Ok` if the open cell may be forked or made public, which changes none of its extents, as a
    /// version and a public base may.
    pub fn may_manage(self) -> Result<()> {
        match self.role {
            CellRole::Writer | CellRole::Version => Ok(()),
        }
    }
}

/// cladefs: what a request changes of an open cell, which [`LiveCell::admit`] admits it to change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Changing {
    /// What it holds: its extents and commits ([`CellAccess::may_write`]).
    Contents,
    /// Its capacity ([`CellAccess::may_resize`]).
    Capacity,
    /// Its versions: making, dropping, or sharing versions ([`CellAccess::may_version`]).
    Versions,
    /// Its cell, not what it holds: forks and publicity ([`CellAccess::may_manage`]).
    Cell,
}

/// cladefs: the errno of the uploader's failure (`Failure::errno`): `EIO`, logged, for one the
/// open cell failed to read or write.
fn upload_errno(failure: local_cell::upload::Failure) -> Errno {
    crate::bucket::errno(&failure).unwrap_or_else(|| {
        log::error!("cladefs: uploading the open cell's commits: {failure}");
        Errno::EIO
    })
}

/// cladefs: the errno of a read from the bucket that failed with `error`: the uploader's failure's,
/// or the open cell's (TASK-165.8).
fn fetch_errno(error: anyhow::Error) -> Errno {
    match error.downcast::<local_cell::upload::Failure>() {
        Ok(failure) => upload_errno(failure),
        Err(error) => errno(error),
    }
}

/// The errno of the open cell's error, as doc-4 has them: each of the open cell's errors its own,
/// and any other the open cell failing to read or write, `EIO`, logged. The one list of them, which
/// every request shares.
pub fn errno(error: anyhow::Error) -> Errno {
    if let Some(&errno) = error.downcast_ref::<Errno>() {
        // cladefs: one said already, as a halt's (`crate::halt`), passed on as it was.
        errno
    } else if error.is::<NoExtent>() {
        Errno::ENOENT
    } else if error.is::<SealedExtent>() || error.is::<SpentExtent>() || error.is::<OtherCell>() {
        Errno::EPERM
    } else if error.is::<NoSpace>()
        || error.is::<TooSmall>()
        || error.is::<local_cell::footprint::DiskFull>()
    {
        // cladefs: and its disk, or its tenant's limits, refusing it (doc-22).
        Errno::ENOSPC
    } else if error.is::<Unaligned>()
        || error.is::<Unsectored>()
        || error.is::<TooLong>()
        || error.is::<local_cell::LastSequence>()
    {
        Errno::EINVAL
    } else if full_disk(&error) {
        // cladefs: the host's disk refusing what the open cell makes for the request, a raw file or
        // a segment's, its admission past (doc-22, TASK-539.12): a full disk to the guest, as its
        // admission's refusal is, not an I/O error. An open cell failed says so instead, and has
        // none.
        Errno::ENOSPC
    } else {
        log::error!("cladefs: extent store: {error:#}");
        Errno::EIO
    }
}

/// cladefs: `error`, a write's, as its [`errno`], which says whether the cell itself has no room for
/// the write ([`is_cell_full`]): to its guest that is a full disk, as its host's disk or its
/// tenant's limits without room are, but those get room again without the cell.
fn write_error(error: anyhow::Error) -> anyhow::Error {
    let is_full = error.is::<NoSpace>();
    let errno = errno(error);
    if is_full { anyhow::Error::new(NoSpace).context(errno) } else { errno.into() }
}

/// cladefs: whether `error`, of a write to an open cell, is that the cell itself has no room for it,
/// not its host's disk, nor its tenant's limits.
pub fn is_cell_full(error: &anyhow::Error) -> bool {
    error.is::<NoSpace>()
}

/// cladefs: whether `error` is the host's disk saying it is full.
pub(crate) fn full_disk(error: &anyhow::Error) -> bool {
    error.chain().filter_map(|cause| cause.downcast_ref::<std::io::Error>()).any(|err| {
        err.raw_os_error() == Some(libc::ENOSPC) || err.kind() == std::io::ErrorKind::StorageFull
    })
}

/// A cell as one user of it has it, a guest's filesystem or the daemon working on it: the cell in
/// memory ([`LiveCell`]), which it derefs to, what of it this user maps, and how it reads it. See
/// the module docs.
pub struct OpenCell {
    live: Arc<LiveCell>,
    window: WindowSlot,
    /// The arenas of physical memory its extents' pages are of (TASK-43).
    arenas: Arenas,
    /// Of one opened for a guest, of a fork of a version, its version's read evidence of its
    /// tenant's: what predicts its reads, fetched ahead, and its guest's boot, measured against it,
    /// and recorded, if it records (`crate::evidence`, TASK-702.2, TASK-702.3).
    evidence: Option<crate::evidence::Evidence>,
    /// RAII membership guard for the host-wide adaptive [`crate::hydrate::HostHydrator`]
    /// keyed by parent version [`bucket_cell::layout::Origin`] (board 15562).
    hydration: Option<crate::hydrate::ForkGuard>,
    /// Monotonic counter bumped whenever `OpenCell::free` replaces a live `DaxWindow` extent
    /// mapping with zeros (hotbed review 270 finding 1489).
    window_freed: std::sync::atomic::AtomicU64,
    /// What reads its extents whose data is in the bucket: of the bucket its uploader keeps the
    /// cell in, keeping what it fetches in the host's cache, if it has one.
    fetcher: Arc<crate::bucket::HostFetcher>,
    /// What its user holds the cell by, the last of its fields to go ([`Opening::attach_holding`]).
    held: Option<Held>,
}

/// What a user of a cell in memory holds it by while it has it open, as the daemon's hold of the
/// cell in its table is (`crate::cell_table::Hold`): let go once its [`OpenCell`] is wholly gone,
/// whoever had the last of it, and nothing reads or writes the cell through it any more.
pub type Held = Arc<dyn std::any::Any + Send + Sync>;

impl std::ops::Deref for OpenCell {
    type Target = LiveCell;

    fn deref(&self) -> &LiveCell {
        &self.live
    }
}

/// Lets `cell` go, and, if this was its last reference, closes it ([`OpenCell::close`]), holding no
/// thread as it waits: as every holder of one of the daemon's lets it go (doc-24), so that whichever
/// holds it last, a connection's teardown, a request or a fork, closes it, awaited. For a holder
/// with nobody to tell that its close failed ([`release_checked`]), which is logged.
pub async fn release(cell: Arc<OpenCell>) {
    // Logged by the close itself, and what it lost kept by its host (`Host::lost_commits`).
    let _ = release_checked(cell).await;
}

/// [`release`], failing as its close does ([`OpenCell::close`]), if this was its last reference.
pub async fn release_checked(cell: Arc<OpenCell>) -> Result<()> {
    let Some(cell) = Arc::into_inner(cell) else { return Ok(()) };
    // Last-owner cleanup must outlive even a disconnected control call.
    crate::caller::finish_to_end(cell.close()).await
}

impl OpenCell {
    /// The cell in memory it is of.
    pub fn live(&self) -> &Arc<LiveCell> {
        &self.live
    }

    /// Lets the cell go: what its guest's boot read measured and written, and nothing of it mapped
    /// or read ahead any more; and the cell itself closed ([`LiveCell::close`]), which it returns
    /// the end of, if nothing else has it, as the daemon's cells in memory have another holder
    /// until they are closed.
    pub async fn close(self) -> Result<()> {
        let Self { live, window, arenas, evidence, hydration, window_freed: _, fetcher, held } =
            self;
        // At once, before any wait: what opens the cell again meanwhile waits for its close (board
        // 11340). Nothing else gets it from here, its one holder.
        if Arc::strong_count(&live) == 1 {
            live.local.closing();
        }
        // Release adaptive base-hydration fork membership immediately so background GETs pause.
        drop(hydration);
        if let Some(evidence) = evidence {
            evidence.close().await;
        }
        drop((window, arenas, fetcher));
        drop(held);
        match Arc::into_inner(live) {
            Some(live) => live.close().await,
            None => Ok(()),
        }
    }

    /// Best-effort control hook: pushes this forked cell's or kept version's `Origin` straight to
    /// Stage 2 full `PartCache` hydration (subject to disk-pressure and capacity guardrails,
    /// board 15562, board 15656). Returns `false` if this cell has no version origin or no
    /// `PartCache`.
    pub fn warm_base(&self) -> bool {
        if let Some(guard) = self.hydration.as_ref() {
            return self.host.hydrator().warm_origin(guard.origin());
        }
        if let Some(origin) = self.version_origin() {
            return self.host.hydrator().warm_origin_with(origin, &self.local, &self.fetcher);
        }
        false
    }

    /// The size of the blocks extents are read and written in.
    pub const BLOCK_SIZE: u32 = host_cell::BLOCK_SIZE;

    /// The most bytes an extent holds (doc-4's `max_extent`).
    pub const MAX_EXTENT: u64 = 64 << 20;

    /// cladefs: the most bytes of its own a read or a write holds as it copies, whatever its length
    /// (TASK-149.17): which a VM process names, so that a connection of the extent daemon's held
    /// a copy of each of its requests' whole lengths, as many as it serves at once, past what the
    /// protocol bounds of it.
    pub const PIECE: usize = 1 << 20;

    /// A new cell directory at `path`, which must not exist, holding at most `capacity` bytes, with
    /// a cell of its own. cladefs: kept in this host's bucket, or, where this is no host of
    /// cladefs's system, a file bucket of its own, which its description names
    /// (`host_cell::create`, TASK-165.6), opened as this process opens open cells
    /// ([`Opening::here`]).
    #[cfg(not(madsim))]
    pub async fn create(path: impl AsRef<Path>, capacity: u64) -> Result<Self, Error> {
        Opening::here(crate::ArenaChoice::PublicOnly)?
            .create(path, capacity, CellOf::New(host_cell::DEFAULT_TENANT))
            .await
    }

    /// cladefs: what reads the extents the open cell holds whose data is in the bucket, at their
    /// locations there, keeping what it fetches in the host's cache, if its uploader has one
    /// (TASK-165.8).
    fn fetcher(&self) -> Arc<crate::bucket::HostFetcher> {
        self.fetcher.clone()
    }

    /// cladefs: whether what its guest reads now is its boot's, which its version's read evidence
    /// measures, and may record ([`OpenCell::guest_read`], TASK-702.2, TASK-702.3).
    pub fn records_reads(&self) -> bool {
        self.evidence.as_ref().is_some_and(crate::evidence::Evidence::records)
    }

    /// cladefs: says its guest read `len` bytes at `offset` in `extent`, begun at `began`, by a
    /// `READ`, a `MAP` or a fault, or through a device of its image this process mounts
    /// (`cladefs_fs::OpenCellDevice`, board 16943), which its boot takes, if it is within it
    /// ([`OpenCell::records_reads`], TASK-702.2).
    pub fn guest_read(&self, extent: ExtentId, offset: u64, len: u64, began: std::time::Instant) {
        if let Some(evidence) = &self.evidence {
            evidence.read(extent, offset, len, began);
        }
    }

    /// cladefs: of an open cell opened for a guest, a fork of a version, what its version's read
    /// evidence predicts it reads (TASK-702.2).
    #[cfg(test)]
    pub fn predicted(&self) -> Option<crate::evidence::Predicted> {
        self.evidence.as_ref().map(crate::evidence::Evidence::predicted)
    }

    /// cladefs: of an open cell opened for a guest, a fork of a version, its version's read
    /// evidence: for tests of what it does.
    #[cfg(any(test, feature = "testing"))]
    pub fn evidence(&self) -> Option<&crate::evidence::Evidence> {
        self.evidence.as_ref()
    }

    /// cladefs: a read's of `extent` from the extent cache ([`OpenCell::read_cached`]).
    #[cfg(test)]
    pub async fn read_from_cache(
        &self,
        extent: ExtentId,
        offset: u64,
        data: &mut [u8],
    ) -> Result<bool> {
        self.read_cached(extent, offset, data).await
    }

    /// Spawns a bounded background warm wave hydrating up to 160 newest single-part remote
    /// segments (`<= extent_frame::PART` uncompressed live data, capped at 64 MiB uncompressed
    /// estimate; actual RAM admission is strictly bounded to half of governed `PartMemory`) into
    /// `PartCache` and `PartMemory` (board 16874). It goes on for as long as the
    /// cell is in memory, this view of it gone, and keeps it from nothing.
    pub fn spawn_warm_small_segments(&self) {
        if !self.fetcher.keeps_parts() {
            return;
        }
        const MAX_SEGMENT_BYTES: u64 = extent_frame::PART;
        const MAX_SEGMENTS: usize = 160;
        const MAX_TOTAL_BYTES: u64 = 64 << 20;
        // Best-effort speculative warm: skip silently if cell is halted or closing.
        let Ok(keys) =
            self.local.small_remote_segments(MAX_SEGMENT_BYTES, MAX_SEGMENTS, MAX_TOTAL_BYTES)
        else {
            return;
        };
        if keys.is_empty() {
            return;
        }
        let alive = Arc::downgrade(&self.live);
        self.fetcher.spawn_warm_small_segments(keys, move || alive.strong_count() > 0);
    }

    /// Starts (or reuses) the background read of this cell's persistent boot read-evidence
    /// prediction (`Of::for_cell(cell)`) so `take_disk_cell_open` overlaps the bucket `LIST`+`GET`
    /// with returning to the caller before `fuse::open_disk` runs.
    pub fn start_disk_evidence_prediction(&self) {
        if !self.fetcher.keeps_parts() || self.local.keys().is_revoked() || self.is_public() {
            return;
        }
        drop(crate::evidence::start_cell_prediction(
            &self.host,
            self.cell(),
            self.bucket.clone(),
            self.local.keys().clone(),
            self.fetcher.runtime(),
        ));
    }

    /// Opens a persistent boot read-evidence handle for this disk cell (recording logical reads
    /// during the boot window and exposing the prediction future for parallel prefetch). None of
    /// an ephemeral cell, which no later opening of a cell in the bucket reads as its own: a fork
    /// of a version, ephemeral or not, records and predicts its version's evidence as it reads
    /// (`crate::evidence::Evidence`, board 16943).
    pub fn open_disk_evidence(&self) -> Option<crate::evidence::DiskEvidence> {
        if self.local.keys().is_revoked() || self.is_public() || self.is_ephemeral() {
            return None;
        }
        Some(crate::evidence::DiskEvidence::opened_on(
            &self.host,
            self.cell(),
            self.bucket.clone(),
            self.local.keys().clone(),
            self.fetcher.runtime(),
            self.access().may_write().is_ok(),
        ))
    }

    /// cladefs: of an open cell at a version, about to fork it into a cell of `tenant`'s for a
    /// guest, begins fetching what its version's evidence of `tenant`'s predicts into the host's
    /// part cache, as the fork is made, seconds before its child opens and its guest reads: the
    /// child's extents are the version's (`crate::evidence::prefetch_fork_on`, board 16958).
    /// Nothing of a cell at no version, revoked, or without a host's part cache.
    pub fn prefetch_forks_prediction(&self, tenant: u64) {
        let origin = self.uploader.as_ref().and_then(|up| up.at_version_origin());
        let Some(origin) = origin else { return };
        if self.local.keys().is_revoked() || !self.fetcher.keeps_parts() {
            return;
        }
        let reading = crate::evidence::Reading {
            local: self.local.clone(),
            arenas: self.arenas.clone(),
            fetcher: self.fetcher.clone(),
        };
        let of = bucket_cell::evidence::Of { origin, tenant };
        let (bucket, ring) = (self.bucket.clone(), self.local.keys().clone());
        crate::evidence::prefetch_fork_on(&self.host, of, bucket, ring, reading);
    }

    /// Prefetches resolved disk-cell `(ExtentId, offset, len)` runs in boot order into
    /// `PartCache`, and into `ExtentCache` RAM as far as `how` says, which its reader knows: a
    /// device this process mounts a filesystem on reads around the extent cache (board 16978).
    /// Bounded by `DISK_PREFETCH_MAX_BYTES`.
    pub async fn prefetch_disk_extents(
        self: &Arc<Self>,
        extents: Vec<(ExtentId, u64, u64)>,
        how: crate::evidence::Ahead,
        should_continue: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        let reading = crate::evidence::Reading {
            local: self.local.clone(),
            arenas: self.arenas.clone(),
            fetcher: self.fetcher.clone(),
        };
        crate::evidence::prefetch_extents(reading, extents, how, should_continue).await;
    }

    /// Reads the bytes at `offset` in `extent` into `buffers`, in order (`READ`). Blocks never
    /// written read as zeros. cladefs: what it reads in, from the bucket or the cache's page-ins,
    /// awaited, holding no thread (doc-24).
    pub async fn read(
        &self,
        extent: ExtentId,
        offset: u64,
        buffers: &mut [VolatileSliceMut<'_>],
    ) -> Result<()> {
        let len = buffers.iter().map(VolatileSliceMut::len).sum::<usize>();
        stats::add(Counter::Reads, 1);
        stats::add(Counter::ReadBytes, len as u64);
        // cladefs: nothing a panic went through or whose reader pin expired is read (`crate::halt`).
        self.check_live()?;
        // cladefs: a piece at a time, as the extent daemon's memory holds no more of a request
        // (TASK-149.17); once at least, as a read of nothing finds whether the extent is there.
        let mut piece = vec![0; len.min(Self::PIECE)];
        let mut done = 0;
        loop {
            let data = &mut piece[..(len - done).min(Self::PIECE)];
            let at = offset.checked_add(done as u64).ok_or(Errno::EINVAL)?;
            // cladefs: re-check halt and pin lease on each piece and before publishing plaintext
            // into the caller's buffers so a concurrent `forget` or expired pin cannot slip data
            // out (board 5542, board 2704, board 18895).
            self.check_live()?;
            if !self.read_cached(extent, at, data).await? {
                self.check_live()?;
                self.read_stored(extent, at, data).await?;
            }
            self.check_live()?;
            scatter(buffers, done, data);
            done += data.len();
            if done == len {
                return Ok(());
            }
        }
    }

    /// cladefs: reads as [`OpenCell::read`] does, into `data`, a buffer of this process's own, from
    /// the cell itself, or object storage, never through the extent cache: for a device this
    /// process mounts a filesystem on (`storage::device`), whose kernel caches the pages it reads
    /// itself, which the extent cache would hold a second time, at 2.4 times the cost of a read
    /// (board 8260). The extent cache is for what windows map, and their guests read.
    pub async fn read_uncached(
        &self,
        extent: ExtentId,
        offset: u64,
        data: &mut [u8],
    ) -> Result<()> {
        stats::add(Counter::Reads, 1);
        stats::add(Counter::ReadBytes, data.len() as u64);
        self.check_live()?;
        self.read_stored(extent, offset, data).await?;
        self.check_live()
    }

    /// Reads `extent` at `offset` into `data` using already-resident `ExtentCache` slabs when
    /// available, and otherwise reading directly from storage (`read_stored`) without allocating
    /// any new `ExtentCache` slabs (board 15816). Used by `reclaim_disk_private` verification so
    /// reclaiming cold Firecracker private pages does not copy them into `cladefsd_memory_bytes`.
    pub async fn read_no_fill(&self, extent: ExtentId, offset: u64, data: &mut [u8]) -> Result<()> {
        stats::add(Counter::Reads, 1);
        stats::add(Counter::ReadBytes, data.len() as u64);
        self.check_live()?;
        if let Some((_, false)) = self.local.extent(extent).map_err(errno)? {
            let end = offset.checked_add(data.len() as u64).ok_or(Errno::EINVAL)?;
            if end > Self::MAX_EXTENT {
                return Err(Errno::EINVAL);
            }
            if let Some(arena) = self.arenas.of(extent)
                && self.host.cache().try_read_present(arena, extent, offset, data)?
            {
                self.check_live()?;
                return Ok(());
            }
        }
        self.read_stored(extent, offset, data).await?;
        self.check_live()
    }

    /// cladefs: reads `extent`'s bytes at `offset` from the extent cache, if it is sealed: which
    /// pages them in from the open cell, or object storage, unless they are in memory already, read
    /// by any open cell or fork before (TASK-32). Returns whether it read them: not an open
    /// extent's, nor one the open cell doesn't hold.
    async fn read_cached(&self, extent: ExtentId, offset: u64, data: &mut [u8]) -> Result<bool> {
        self.check_live()?;
        if self.arenas.own().is_none() {
            return Ok(false);
        }
        let Some((len, false)) = self.local.extent(extent).map_err(errno)? else {
            return Ok(false);
        };
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::EINVAL)?;
        if end > Self::MAX_EXTENT {
            return Err(Errno::EINVAL);
        }
        // Past its end, zeros.
        let held = len.saturating_sub(offset).min(data.len() as u64) as usize;
        let (bytes, zeros) = data.split_at_mut(held);
        zeros.fill(0);
        if bytes.is_empty() {
            return Ok(true);
        }
        let cached = self.cached(extent, len).await?;
        match cached.read(offset, bytes).await {
            Ok(()) => {
                self.check_live()?;
                Ok(true)
            }
            // A revoked or halted cell must never fall back to `read_stored` (board 5542,
            // board 2704).
            Err(Errno::EACCES) => Err(Errno::EACCES),
            // Freed meanwhile, or its page-in failed: as the open cell says.
            Err(errno) => {
                self.check_live()?;
                log::debug!("cladefs: reading {extent:?} at {offset} from the cache: {errno:?}");
                Ok(false)
            }
        }
    }

    /// Reads a sealed extent's bytes from the open cell, or, cladefs, from object storage, if the
    /// open cell holds it without its data.
    async fn read_stored(&self, extent: ExtentId, offset: u64, data: &mut [u8]) -> Result<()> {
        stats::add(Counter::ReadStoredBytes, data.len() as u64);
        match host_fs::blocking_async(|| self.local.read(extent, offset, data)).await {
            Err(ref error)
                if let Some(in_bucket) = error.downcast_ref::<local_cell::BucketData>() =>
            {
                let (location, len) = (in_bucket.location.clone(), data.len() as u64);
                // cladefs: what the cell holds of it now, if a relocation moved it meanwhile
                // (doc-27), read as first, into a buffer allocated only if the bucket reports it
                // lost (board 12313).
                let again = || {
                    let mut here = vec![0; data.len()];
                    local_cell::upload::blocking(|| self.local.read(extent, offset, &mut here))?;
                    Ok(here)
                };
                let fetcher = self.fetcher();
                let followed =
                    fetcher.read_following_chunks(extent, location, (offset, len), again);
                match followed.await.map_err(fetch_errno)? {
                    crate::bucket::Followed::Fetched(fetched) => {
                        let copied = fetched.copy_into(data);
                        data[copied..].fill(0);
                    }
                    crate::bucket::Followed::Here(here) => data.copy_from_slice(&here),
                }
                Ok(())
            }
            read => read.map_err(errno),
        }
    }

    /// Frees `extent`, if the open cell holds it (`FREE`).
    pub fn free(&self, extent: ExtentId) -> Result<()> {
        let admitted = self.admit(Changing::Contents)?;
        admitted.local().free(extent).map_err(errno)?;
        // cladefs: its pages, unless another open cell that asked for them holds it still, which
        // reads them through itself (TASK-79.7): one that holds it reads them anew.
        if let Some(arena) = self.arenas.of(extent) {
            // Cache eviction is best-effort; another live opener reloads from storage.
            let _ = self.host.cache().freed(&self.local, arena, extent);
        }
        // cladefs: the window's mappings of it, which kept its pages, map zeros instead: a guest
        // rewriting the same blocks, sealing each version (a database's log, fsynced at each
        // transaction), filled the cache with pages only the window's mappings kept, which no
        // eviction could take (ENOMEM). Match by stable `ExtentId` so a concurrent public
        // promotion rebind can never hide the freed extent from `map_zeros_over_extent` (hotbed
        // review 408 #2496).
        let mut dax = self.window.dax.lock(&self.halt)?;
        let Some(dax) = dax.as_mut() else { return Ok(()) };
        let freed = dax.map_zeros_over_extent(extent);
        if !freed.is_empty() {
            self.window_freed.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        let mut changes = self.window.changes.lock(&self.halt)?;
        for range in freed {
            changes.record(range.start, range.end - range.start, WindowChangeKind::Freed);
        }
        Ok(())
    }

    /// The sealed `extent`, of `len` bytes, in the cache: read from this open cell if no other open
    /// cell has it cached.
    async fn cached(&self, extent: ExtentId, len: u64) -> Result<Arc<CachedExtent>> {
        self.arenas.cached(&self.local, self.fetcher(), extent, len).await
    }

    /// cladefs: the arena of physical memory its own extents' pages are of
    /// ([`ArenaChoice`]): its tenant's, or the default.
    pub fn arena(&self) -> Option<ArenaId> {
        self.arenas.own()
    }
}

/// cladefs: that an extent is reachable from a published generation (TASK-234): a public open cell,
/// a generation or a base, holds it, so that every tenant attaching or forking it may read it. Only
/// an open cell makes one, having found so ([`Arenas::public_reach`]): its field is this
/// module's. The extent cache moves a tenant's copy of an extent to the default arena, which every
/// VM process maps, only with one naming that extent (`cache::CachedIn::Public`).
pub struct PublicReach(ExtentId);

impl PublicReach {
    /// The extent reachable.
    pub fn extent(&self) -> ExtentId {
        self.0
    }
}

/// cladefs: the arenas of physical memory an open cell's extents' pages are of (TASK-43).
#[derive(Clone)]
pub struct Arenas {
    host: Arc<crate::Host>,
    /// The open cell's, its tenant's, held for as long as the open cell and what reads into the
    /// extent cache for it, which clone these, allocate in it (TASK-79.36); or the explicit host policy.
    own: ArenaChoice,
    /// The public cells of its own and those it was forked from, as its directory marks them,
    /// whose extents' pages are of the default arena.
    public: Arc<std::collections::BTreeSet<u64>>,
}

impl Arenas {
    /// The open cell's arena.
    fn own(&self) -> Option<ArenaId> {
        match &self.own {
            ArenaChoice::Tenant(arena) => Some(arena.id()),
            ArenaChoice::PublicOnly => Some(ArenaId::DEFAULT),
            ArenaChoice::BypassCache => None,
        }
    }

    fn of(&self, extent: ExtentId) -> Option<ArenaId> {
        let own = self.own()?;
        Some(if self.public.contains(&extent.cell) { ArenaId::DEFAULT } else { own })
    }

    fn cached_in(&self, local: &LocalCell<HostDir>, extent: ExtentId) -> Result<CachedIn> {
        let arena = self.of(extent).ok_or(Errno::EACCES)?;
        Ok(match self.public_reach(local, extent) {
            Some(reach) => CachedIn::Public(reach),
            None => CachedIn::Arena(arena),
        })
    }

    /// The sealed `extent`, of `len` bytes, of `local`, the cell of the open cell these are the
    /// arenas of, in the cache: read from `local`, or through `fetcher`, if no other open cell has
    /// it cached. What the open cell reads, and what its fork's prefetch reads ahead of its guest
    /// (`crate::evidence`), read through.
    pub async fn cached(
        &self,
        local: &Arc<LocalCell<HostDir>>,
        fetcher: Arc<crate::bucket::HostFetcher>,
        extent: ExtentId,
        len: u64,
    ) -> Result<Arc<CachedExtent>> {
        let cached_in = self.cached_in(local, extent)?;
        self.host.cache().cached(local, cached_in, Some(fetcher), extent, len).await
    }

    /// cladefs: that `extent` is reachable from a published generation, if it is: `local`'s cell
    /// is public, a generation or a base its directory marks so, and holds it sealed (TASK-234).
    fn public_reach(&self, local: &LocalCell<HostDir>, extent: ExtentId) -> Option<PublicReach> {
        if !self.public.contains(&local.description().cell.id) {
            return None;
        }
        let held = local.extent(extent);
        matches!(held, Ok(Some((_, false)))).then_some(PublicReach(extent))
    }
}
