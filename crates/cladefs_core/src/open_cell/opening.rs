// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Opening, creating, taking, placing, and deleting cells through [`Opening`]: bringing one into
//! memory ([`LiveCell`]), and giving a user of it its view of it ([`OpenCell`], [`Opening::attach`]).

use super::{Arenas, CellHolding, ExtentInfo, Held, LiveCell, OpenCell, Parts, VersionInfo, Whose};
use crate::cell_dir;
use crate::error::{Errno, Error, Result};
use crate::host_cell::{self, CellOf};
use crate::pages::Arena;
use crate::window_slot::WindowSlot;
use bucket_cell::cell::Kind;
use bucket_cell::layout::CellId;
use bucket_cell::trace;
use local_cell::{HostDir, LocalCell};
use std::path::Path;
use std::sync::Arc;

/// The markers of a cell directory that nothing opens for its writes: closed for a hand-over, its
/// cell offered to a target (whoever opens it withdraws the offer first), brought by one that isn't
/// done, or left half promoted by a build before (boards 11369, 14722, 14975).
const OPENED: &[&str] = &[cell_dir::OFFERED, cell_dir::STAGED, local_cell::PROMOTING_MARKER];

/// Those of [`OPENED`] of one that nothing reads either.
const READ: &[&str] = &[cell_dir::STAGED, local_cell::PROMOTING_MARKER];

/// Whether the cell directory at `path` is of a cell that a build before left half promoted: it neither
/// opens nor moves, as its target couldn't open it either.
pub async fn half_promoted(path: &Path) -> Result<bool, Error> {
    marked(path, &[local_cell::PROMOTING_MARKER]).await
}

/// Whether the cell directory at `path` has one of `markers`: a `stat` that fails is its error, as
/// a directory opened that shouldn't be is a cell with two owners.
async fn marked(path: &Path, markers: &[&str]) -> Result<bool, Error> {
    for marker in markers {
        if host_fs::aio::exists(path.join(marker)).await.map_err(Error::new)? {
            if *marker == local_cell::PROMOTING_MARKER {
                log::warn!(
                    "cladefs: neither opening nor moving {}: a build before left it half \
                     promoted; its cell is in the bucket once its head says it is persistent, and \
                     this copy is to be dropped; else only deleting the cell is left",
                    path.display()
                );
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where an opening may place data. Only default-tenant and published
/// cells may use the default arena for their own pages.
#[derive(Clone)]
pub enum ArenaChoice {
    Tenant(Arc<Arena>),
    PublicOnly,
    /// Host work without mappings or extent-cache reads.
    BypassCache,
}

impl ArenaChoice {
    /// A newly created directory cannot already be published. Reject a
    /// mismatch before allocating a cell ID or acquiring a writer's placement.
    fn check_creation(&self, of: CellOf) -> Result<(), Error> {
        let tenant = match of {
            CellOf::New(tenant) => tenant,
            CellOf::Named(cell) | CellOf::Minted(cell) | CellOf::Taken(cell) => cell.tenant,
        };
        if matches!(self, Self::PublicOnly) && tenant != host_cell::DEFAULT_TENANT {
            return Err(Errno::EACCES.into());
        }
        Ok(())
    }
}

/// cladefs: how an open cell is opened, created, or taken ([`Opening::open`], [`Opening::create`],
/// [`Opening::take`], TASK-165.9).
pub struct Opening {
    /// The host context this open cell runs on (board 10962).
    pub host: Arc<crate::Host>,
    arena: ArenaChoice,
    /// Whether a guest boots from it: of a fork of a version, what its version's read evidence
    /// predicts its guest reads is fetched ahead, and what it reads measured and recorded
    /// (`crate::evidence`, TASK-702.3).
    pub guest: bool,
    /// Whether what reads it goes around the extent cache: a device this process mounts a
    /// filesystem on, whose kernel caches what it reads (`OpenCell::read_uncached`, board 8260), so
    /// that what its version's evidence predicts is fetched into the host's part cache alone, which
    /// those reads read, never read into memory none of them reads (`crate::evidence::Ahead`, board
    /// 16958).
    pub around_cache: bool,
    /// How its uploader keeps its cell in its bucket, taking its head.
    pub keeping: local_cell::upload::Options,
    /// An already-fetched head read bound to its source bucket and cell ID, reused on the first
    /// inspect/open attempt when the directory resolves to the same bucket and cell.
    initial_head: Option<host_cell::BoundHead>,
}

/// Metadata-only snapshot returned by [`Opening::inspect`] for a closed cell (board 16190,
/// review 724 #4459): carries cell metadata and durability counters without exposing an
/// [`OpenCell`] or readable extent coordinates.
#[derive(Clone, Debug)]
pub struct InspectedCell {
    pub cell: CellId,
    pub kind: Option<Kind>,
    pub info: ExtentInfo,
    pub holding: CellHolding,
    pub root: Vec<u8>,
    pub versions: Vec<VersionInfo>,
    pub public: bool,
    pub committed: u64,
    pub durable: Option<local_cell::upload::InspectedDurability>,
    pub ephemeral: bool,
    pub disk_bytes: u64,
    pub disk_charged: u64,
    pub granted: u64,
}

impl Opening {
    /// As `host` opens open cells where no host's daemon serves them.
    pub fn here_on(host: Arc<crate::Host>, arena: ArenaChoice) -> Result<Self, Error> {
        let keeping = host_cell::keeping_on(&host)?;
        Ok(Self::keeping_on(host, keeping, arena))
    }

    #[cfg(not(madsim))]
    pub fn here(arena: ArenaChoice) -> Result<Self, Error> {
        Self::here_on(crate::Host::process().clone(), arena)
    }

    pub fn keeping_on(
        host: Arc<crate::Host>,
        keeping: local_cell::upload::Options,
        arena: ArenaChoice,
    ) -> Self {
        let around_cache = matches!(arena, ArenaChoice::BypassCache);
        Self { host, arena, guest: true, around_cache, keeping, initial_head: None }
    }

    #[cfg(not(madsim))]
    pub fn keeping(keeping: local_cell::upload::Options, arena: ArenaChoice) -> Self {
        Self::keeping_on(crate::Host::process().clone(), keeping, arena)
    }

    /// Sets whether a guest boots from the open cell ([`Opening::guest`]).
    pub fn guest(mut self, guest: bool) -> Self {
        self.guest = guest;
        self
    }

    /// Opens for host work that boots no guest: nothing is fetched ahead for it, nor its reads
    /// taken for its version's evidence ([`Opening::guest`], TASK-79.17).
    pub fn for_host(self) -> Self {
        self.guest(false)
    }

    /// Opens for reads that go around the extent cache, a device's this process mounts a
    /// filesystem on ([`Opening::around_cache`]).
    pub fn reading_around_cache(mut self) -> Self {
        self.around_cache = true;
        self
    }

    /// Sets how the open cell's uploader keeps its cell in its bucket ([`Opening::keeping`]).
    pub fn with_keeping(mut self, keeping: local_cell::upload::Options) -> Self {
        self.keeping = keeping;
        self
    }

    /// Reuses an already-fetched [`host_cell::BoundHead`] on the first inspect or open attempt
    /// when the directory resolves to the same bucket instance and cell ID.
    pub fn with_initial_head(mut self, head: host_cell::BoundHead) -> Self {
        self.initial_head = Some(head);
        self
    }

    /// Inspects metadata of the closed cell at `path` strictly read-only without taking its bucket
    /// head, mutating local disk, fencing an active writer, or returning an [`OpenCell`]
    /// (board 16190, review 724 #4453–#4461).
    pub async fn inspect(self, path: impl AsRef<Path>) -> Result<InspectedCell, Error> {
        self.inspect_for_read(path).await?.ok_or_else(|| Errno::ESTALE.into())
    }

    /// As [`Self::inspect`], returning None for a take that needs recovery.
    pub async fn inspect_for_read(
        self,
        path: impl AsRef<Path>,
    ) -> Result<Option<InspectedCell>, Error> {
        let path = path.as_ref();
        let span = trace::Span::start("store.inspect");
        span.set_with(trace::STORE, || path.display().to_string());
        let inspected = async {
            let ephemeral = host_fs::blocking_async(|| host_cell::is_ephemeral(path)).await?;
            // Reading a persistent cell writes nothing to its directory, offered to a target or not.
            let inspected = if ephemeral { OPENED } else { READ };
            let busy = marked(path, inspected).await?;
            if busy {
                return Err(Errno::EBUSY.into());
            }
            if ephemeral {
                return self.inspect_opened(path, &span).await.map(Some);
            }
            let keeping = self.keeping.clone();
            let Some((meta, _)) = host_cell::inspect_with_bucket_and_head_on(
                &self.host,
                path,
                keeping,
                self.initial_head.clone(),
            )
            .await?
            else {
                return Ok(None);
            };
            if crate::bucket::is_forgotten_on(&self.host, meta.cell) {
                return Err(Errno::EACCES.into());
            }
            let public = cell_dir::public_cells_async(path).await?.contains(&meta.cell.id);
            let cell = InspectedCell {
                cell: meta.cell,
                kind: meta.kind,
                info: ExtentInfo {
                    capacity: meta.info.capacity,
                    used: meta.info.used,
                    available: meta.info.available,
                    next_sequence: meta.info.next_sequence,
                    sequence_floor: 0,
                },
                holding: CellHolding {
                    bytes: Whose { own: meta.info.own, inherited: meta.info.inherited },
                    extents: Whose {
                        own: meta.info.own_extents,
                        inherited: meta.info.inherited_extents,
                    },
                },
                root: meta.root,
                versions: VersionInfo::list(meta.versions),
                public,
                committed: meta.committed,
                durable: meta.durability,
                ephemeral: false,
                disk_bytes: meta.disk_bytes,
                disk_charged: meta.disk_charged,
                granted: meta.granted,
            };
            span.set_cell(cell.cell);
            Ok(Some(cell))
        };
        span.run_async(inspected).await
    }

    /// The closed cell at `path` inspected by opening it, as [`Opening::inspect`] does a cell no
    /// bucket keeps, an ephemeral one, or one its bucket has no head of yet, made here: what it
    /// is, read of the open cell, which closes after.
    async fn inspect_opened(self, path: &Path, span: &trace::Span) -> Result<InspectedCell, Error> {
        let open_cell = self.open_live(path).await?;
        let res = (|| -> Result<InspectedCell, Error> {
            Ok(InspectedCell {
                cell: open_cell.cell(),
                kind: open_cell.kind(),
                info: open_cell.info()?,
                holding: open_cell.holding()?,
                root: open_cell.root()?,
                versions: open_cell.versions(),
                public: open_cell.is_public(),
                committed: open_cell.committed()?,
                durable: open_cell.upload_status()?.map(|upload| {
                    local_cell::upload::InspectedDurability {
                        published: upload.taking.is_some(),
                        uploaded: upload.uploaded,
                        pending_bytes: upload.pending_bytes,
                        fsync: upload.fsync,
                        wal: upload.wal,
                    }
                }),
                ephemeral: open_cell.is_ephemeral(),
                disk_bytes: open_cell.disk_bytes(),
                disk_charged: open_cell.disk_charged(),
                granted: open_cell.granted()?.unwrap_or(0),
            })
        })();
        // Logged by the close itself: what is inspected was read, and nothing committed here.
        let _ = open_cell.close().await;
        let cell = res?;
        span.set_cell(cell.cell);
        Ok(cell)
    }

    /// Opens the cell directory at `path`, as of its last commit, for one user of it
    /// ([`Opening::open_live`], [`Opening::attach`]).
    pub async fn open(self, path: impl AsRef<Path>) -> Result<OpenCell, Error> {
        let live = self.open_live(path).await?;
        self.attach_made(live).await
    }

    /// Opens the cell directory at `path`, as of its last commit, into memory: its uploader takes its
    /// cell's head, with the token its placement names or `keeping`'s, and recovers it, the cell's
    /// write-ahead log put after its end (TASK-165.9); a log another writer's commits moved past
    /// refuses (`ESTALE`) until `cladefsctl take` drops it.
    ///
    /// In a span of its own, `store.open` (`bucket_cell::trace`, TASK-258).
    pub async fn open_live(&self, path: impl AsRef<Path>) -> Result<Arc<LiveCell>, Error> {
        let path = path.as_ref();
        let span = trace::Span::start("store.open");
        span.set_with(trace::STORE, || path.display().to_string());
        let opened = async {
            // cladefs: an ephemeral cell's, with no uploader (doc-25, TASK-698.3).
            let ephemeral = host_fs::blocking_async(|| host_cell::is_ephemeral(path)).await?;
            let busy = marked(path, OPENED).await?;
            if busy {
                return Err(Errno::EBUSY.into());
            }
            let live = match ephemeral {
                true => {
                    let (local, bucket, keys, forked) =
                        host_cell::open_ephemeral_on(&self.host, path, &self.keeping).await?;
                    let parts = Parts { local, bucket, uploader: None, keys: Some(keys), forked };
                    LiveCell::opened(self.host.clone(), path, parts).await?
                }
                false => {
                    let opened = host_cell::open_with_bound_head_on(
                        &self.host,
                        path,
                        self.keeping.clone(),
                        self.initial_head.clone(),
                    )
                    .await?;
                    self.live(path, opened).await?
                }
            };
            span.set_cell(live.cell());
            Ok(live)
        };
        // Boxed (board 16379): an opening is a large future, which every caller's wrapper would
        // hold inline, copied frame by frame onto the stack of what polls it.
        Box::pin(span.run_async(opened)).await
    }

    /// The cell `opened` at `path`, in memory.
    pub async fn live(
        &self,
        path: &Path,
        opened: host_cell::Opened,
    ) -> Result<Arc<LiveCell>, Error> {
        let host_cell::Opened { local, bucket, uploader, .. } = opened;
        let forked = uploader.forked_from();
        let parts = Parts { local, bucket, uploader: Some(uploader), keys: None, forked };
        LiveCell::opened(self.host.clone(), path, parts).await
    }

    /// Gives a user of its own `live`, a cell in memory, as this [`Opening`] says: a guest, or host
    /// work ([`Opening::guest`]), which reads it through the extent cache, or around it. Any number
    /// of users one after another, or at once if they change nothing that others do.
    ///
    /// A tenant's (TASK-43): the pages of its own extents, and of those it inherited from other
    /// cells but public ones ([`LiveCell::make_public`]), are of this opening's arena, which it
    /// holds, and what reads into the extent cache for it, until they are gone (TASK-79.36); or of
    /// the default arena, without one. Those of public cells' extents, which every tenant's forks of
    /// them share, are of the default arena.
    pub async fn attach(&self, live: &Arc<LiveCell>) -> Result<OpenCell, Error> {
        self.attached(live, None).await
    }

    /// [`Opening::attach`], for a user that holds the cell by `held`, which goes with what it is
    /// given, or at once if it fails.
    pub async fn attach_holding(
        &self,
        live: &Arc<LiveCell>,
        held: Held,
    ) -> Result<OpenCell, Error> {
        self.attached(live, Some(held)).await
    }

    async fn attached(&self, live: &Arc<LiveCell>, held: Option<Held>) -> Result<OpenCell, Error> {
        // An opening failing once its uploader started, a fork's making perhaps begun (hotbed
        // review 701 #4352).
        fail::fail_point!("open_cell::assembling", |_| Err(Errno::EMFILE.into()));
        live.check_live()?;
        let host = &self.host;
        host.cache().relieve_pressure();
        let (cell, public) = (live.cell(), live.public().clone());
        if matches!(self.arena, ArenaChoice::PublicOnly)
            && cell.tenant != host_cell::DEFAULT_TENANT
            && !public.contains(&cell.id)
        {
            return Err(Errno::EACCES.into());
        }
        let forked = live.forked.clone().filter(|_| self.guest);
        let origin = forked.as_ref().map(|forked| forked.origin);
        let bucket = &live.bucket;
        let fetcher = host_fs::blocking_async(|| {
            crate::bucket::HostFetcher::new_for_origin_on(
                host,
                bucket.clone(),
                self.keeping.cache.clone(),
                origin,
                Some(cell.id),
            )
        })
        .await?;
        let arenas = Arenas { host: host.clone(), own: self.arena.clone(), public };
        let local = &live.local;
        // cladefs: host-wide adaptive base hydrator membership for guest forks (board 15562).
        let hydration = origin
            .filter(|_| fetcher.keeps_parts())
            .map(|origin| host.hydrator().open_fork(origin, local, &fetcher));
        // cladefs: a guest's boot of a fork of a version, whose reads its version's evidence
        // predicts, fetched ahead, and records (TASK-702.2, TASK-702.3).
        let evidence = forked.map(|forked| {
            let (local, arenas) = (local.clone(), arenas.clone());
            let reading = crate::evidence::Reading { local, arenas, fetcher: fetcher.clone() };
            let how = match self.around_cache {
                true => crate::evidence::Ahead::Fetched,
                false => crate::evidence::Ahead::PagedIn,
            };
            crate::evidence::Evidence::opened_on(host, forked, cell, bucket.clone(), reading, how)
        });
        Ok(OpenCell {
            live: live.clone(),
            window: WindowSlot::open(),
            arenas,
            evidence,
            hydration,
            window_freed: Default::default(),
            fetcher,
            held,
        })
    }

    /// [`Opening::attach`]es `live`, just brought into memory for this user alone: closed again if
    /// that fails.
    async fn attach_made(self, live: Arc<LiveCell>) -> Result<OpenCell, Error> {
        match self.attach(&live).await {
            Ok(opened) => Ok(opened),
            Err(err) => {
                // Logged by the close itself; why it closes is its caller's to hear.
                let _ = live.close().await;
                Err(err)
            }
        }
    }

    /// Creates a new disk cell directory at `path`, of `capacity` bytes and the cell `of` says,
    /// opened as this [`Opening`] configures (TASK-364, doc-20).
    pub async fn create(
        self,
        path: impl AsRef<Path>,
        capacity: u64,
        of: CellOf,
    ) -> Result<OpenCell, Error> {
        self.create_kind(path, capacity, of, Kind::Disk).await
    }

    /// Creates a new cell directory at `path`, of `capacity` bytes, the cell `of` says, and `kind`
    /// (TASK-364), opened as this [`Opening`] configures.
    pub async fn create_kind(
        self,
        path: impl AsRef<Path>,
        capacity: u64,
        of: CellOf,
        kind: Kind,
    ) -> Result<OpenCell, Error> {
        let live = self.create_live(path, capacity, of, kind).await?;
        self.attach_made(live).await
    }

    /// Creates a new cell directory at `path`, of `capacity` bytes, the cell `of` says, and `kind`,
    /// and brings the cell into memory, in a span of its own (`store.create`,
    /// `bucket_cell::trace`, TASK-258).
    pub async fn create_live(
        &self,
        path: impl AsRef<Path>,
        capacity: u64,
        of: CellOf,
        kind: Kind,
    ) -> Result<Arc<LiveCell>, Error> {
        self.arena.check_creation(of)?;
        let path = path.as_ref();
        let creating = OpenCell::creating(path, async |span| {
            let keeping = self.keeping.clone();
            let opened =
                host_cell::create_on(&self.host, path, capacity, of, kind, keeping).await?;
            span.set_cell(opened.local.description().cell);
            self.live(path, opened).await
        });
        // Boxed, as an opening is (board 16379).
        Box::pin(creating).await
    }

    /// Creates a new standalone (parentless) ephemeral cell ([`Opening::create_ephemeral_live`]),
    /// opened as this [`Opening`] configures.
    pub async fn create_ephemeral_kind(
        self,
        path: impl AsRef<Path>,
        capacity: u64,
        of: CellOf,
        kind: Kind,
    ) -> Result<OpenCell, Error> {
        let live = self.create_ephemeral_live(path, capacity, of, kind).await?;
        self.attach_made(live).await
    }

    /// Creates a new standalone (parentless) host-local ephemeral cell directory at `path`, of
    /// `capacity` bytes, the new cell `of` says, and `kind`, and brings the cell into memory: never
    /// uploaded, no bucket reference, no versions.
    pub async fn create_ephemeral_live(
        &self,
        path: impl AsRef<Path>,
        capacity: u64,
        of: CellOf,
        kind: Kind,
    ) -> Result<Arc<LiveCell>, Error> {
        self.arena.check_creation(of)?;
        let path = path.as_ref();
        let creating = OpenCell::creating(path, async |span| {
            let (local, bucket, keys) =
                host_cell::create_ephemeral_on(&self.host, path, capacity, of, kind, &self.keeping)
                    .await?;
            span.set_cell(local.description().cell);
            self.ephemeral_live(path, local, bucket, keys).await
        });
        // Boxed, as an opening is (board 16379).
        Box::pin(creating).await
    }

    /// The standalone ephemeral cell `local` at `path`, made and opened by
    /// `host_cell::create_ephemeral_on` or `host_cell::create_ephemeral_unmade_on`, in memory.
    pub async fn ephemeral_live(
        &self,
        path: &Path,
        local: Arc<LocalCell<HostDir>>,
        bucket: Arc<bucket_cell::object_bucket::ObjectBucket>,
        keys: bucket_cell::keys::RingHold,
    ) -> Result<Arc<LiveCell>, Error> {
        let parts = Parts { local, bucket, uploader: None, keys: Some(keys), forked: None };
        LiveCell::opened(self.host.clone(), path, parts).await
    }

    /// Takes `cell` into the cell directory at `path` ([`Opening::take_live`]), opened as this
    /// [`Opening`] configures.
    pub async fn take(
        self,
        path: impl AsRef<Path>,
        capacity: u64,
        cell: CellId,
        token: Option<u64>,
    ) -> Result<OpenCell, Error> {
        let live = self.take_live(path, capacity, cell, token, None).await?;
        self.attach_made(live).await
    }

    /// Takes `cell` into the cell directory at `path`, of `capacity` bytes until a commit of the
    /// cell's sets one, placed at `token`'s placement if given (doc-14, Opening an open cell), and
    /// into memory: a new one if nothing is at `path`, which recovers the cell as the bucket holds
    /// it; or the one there, opened, its write-ahead log dropped if another writer's commits moved
    /// the cell past it (`ESTALE` opening it otherwise), the commits it held, never acknowledged,
    /// lost (doc-7, Recovery on the same host; TASK-165.9). Its head as `initial_head` already read
    /// it, if given, as the directory is opened (board 15702).
    pub async fn take_live(
        &self,
        path: impl AsRef<Path>,
        capacity: u64,
        cell: CellId,
        token: Option<u64>,
        initial_head: Option<bucket_cell::head::Read>,
    ) -> Result<Arc<LiveCell>, Error> {
        self.arena.check_creation(CellOf::Taken(cell))?;
        let path = path.as_ref();
        // cladefs: an open cell made here is opened once, as made, not made, closed and opened
        // again (TASK-449).
        let existing = if !host_fs::aio::exists(path).await.map_err(Error::new)? {
            None
        } else if marked(path, OPENED).await? {
            return Err(Errno::EBUSY.into());
        } else {
            Some(
                host_fs::blocking_async(|| local_cell::host_cell(path))
                    .await
                    .map_err(Error::new)?,
            )
        };
        let opened = if existing.is_none() {
            let kept = self.keeping.clone();
            let of = CellOf::Taken(cell);
            OpenCell::made_placed_on(&self.host, path, (capacity, of, token), None, kept).await?
        } else if existing != Some(cell) {
            let refused = format!("{} holds another cell than {cell}", path.display());
            return Err(Error::new(anyhow::Error::new(Errno::EEXIST).context(refused)));
        } else {
            if let Some(token) = token {
                host_fs::blocking_async(|| OpenCell::place_on(&self.host, path, token)).await?;
            }
            host_cell::take_with_head_on(&self.host, path, self.keeping.clone(), initial_head)
                .await?
        };
        self.live(path, opened).await
    }

    /// Makes a new cell directory at `path`, of `capacity` bytes, the cell `of` says, and `kind`, or,
    /// if none is given, the kind the bucket says the cell is of, placed at `token` if given, and
    /// brings the cell into memory as made (board 16873).
    pub async fn create_placed_live(
        &self,
        path: impl AsRef<Path>,
        (capacity, of, token): (u64, CellOf, Option<u64>),
        kind: Option<Kind>,
    ) -> Result<Arc<LiveCell>, Error> {
        let path = path.as_ref();
        let (kept, made) = (self.keeping.clone(), (capacity, of, token));
        let opened = OpenCell::made_placed_on(&self.host, path, made, kind, kept).await?;
        self.live(path, opened).await
    }

    /// cladefs: a new cell directory at `path`, of `capacity` bytes and `of`, kept in the bucket
    /// at `url`, opened as this [`Opening`] configures: in tests, a memory bucket, which this
    /// process's open cells naming it share.
    #[cfg(any(test, feature = "testing"))]
    pub async fn create_kept(
        self,
        path: impl AsRef<Path>,
        capacity: u64,
        of: CellOf,
        url: &str,
    ) -> Result<OpenCell, Error> {
        self.arena.check_creation(of)?;
        let path = path.as_ref();
        let kept = (Kind::Disk, Some(url), self.keeping.clone());
        let opened =
            host_cell::create_unmade_on(&self.host, path, capacity, of, kept.0, kept.1, kept.2)
                .await?;
        host_fs::blocking_async(|| opened.made()).await.map_err(Error::new)?;
        let live = self.live(path, opened).await?;
        self.attach_made(live).await
    }

    /// The cell `opened` at `path`, opened as this [`Opening`] configures: for what opens a cell's
    /// directory by itself, without a daemon.
    pub async fn opened(self, path: &Path, opened: host_cell::Opened) -> Result<OpenCell, Error> {
        let live = self.live(path, opened).await?;
        self.attach_made(live).await
    }

    /// The ephemeral cell of [`Opening::ephemeral_live`], opened as this [`Opening`] configures.
    pub async fn opened_ephemeral(
        self,
        path: &Path,
        local: Arc<LocalCell<HostDir>>,
        bucket: Arc<bucket_cell::object_bucket::ObjectBucket>,
        keys: bucket_cell::keys::RingHold,
    ) -> Result<OpenCell, Error> {
        let live = self.ephemeral_live(path, local, bucket, keys).await?;
        self.attach_made(live).await
    }
}

impl OpenCell {
    /// cladefs: `make`'s making of a new cell directory at `path`, in a span of its own,
    /// `store.create` (`bucket_cell::trace`, TASK-258), which it names the cell in once it knows
    /// it: a cell made, or taken.
    async fn creating<T>(
        path: &Path,
        make: impl AsyncFnOnce(&trace::Span) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let span = trace::Span::start("store.create");
        span.set_with(trace::STORE, || path.display().to_string());
        span.run_async(make(&span)).await
    }

    /// The cell directory at `path`, as of its last commit. cladefs: opened as this process opens
    /// open cells ([`Opening::here`]).
    #[cfg(not(madsim))]
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Opening::here(crate::ArenaChoice::PublicOnly)?.open(path).await
    }

    /// Makes a new cell directory at `path` on `host`, placed at `token` if given, and returns it
    /// opened, as made: what [`Opening::take_live`] opens. When `expected_kind` is `None` and `of` is
    /// [`CellOf::Taken`], recovers the cell's stored kind from its bucket head.
    async fn made_placed_on(
        host: &crate::Host,
        path: &Path,
        (capacity, of, token): (u64, CellOf, Option<u64>),
        expected_kind: Option<Kind>,
        keeping: local_cell::upload::Options,
    ) -> Result<host_cell::Opened, Error> {
        let keeping =
            local_cell::upload::Options { token: token.unwrap_or(keeping.token), ..keeping };
        let opened = Self::creating(path, async |span| {
            let opened = host_cell::create_unmade_with_kind_on(
                host,
                path,
                capacity,
                of,
                expected_kind,
                None,
                keeping,
            )
            .await?;
            span.set_cell(opened.local.description().cell);
            Ok(opened)
        })
        .await?;
        // cladefs: placed, then made whole, and removed if either fails: made first, a placement
        // failing left a store no placement had placed, which every making after refused
        // (`EEXIST`, board 5668); and the making's last step failing may leave the store looking
        // made.
        let expected_cell = opened.local.description().cell;
        let expected_inode = opened.created_dir_inode;
        let bucket = Arc::clone(&opened.bucket);
        let owned_head = opened
            .owned_bucket_child
            .then_some(bucket_cell::lifecycle::UnmadeHead::OwnedBy { holder: opened.holder });
        let retire_token = token.unwrap_or(opened.token);
        let placed = host_fs::blocking_async(|| {
            if let Some(token) = token {
                opened.place(host, token).map_err(Error::new)?;
            }
            opened.made().map_err(Error::new)
        })
        .await;
        if let Err(err) = placed {
            opened.close().await;
            host_cell::retire_and_discard_created_on(
                host,
                path,
                Some(&bucket),
                Some(expected_cell),
                retire_token,
                expected_inode,
                owned_head,
            )
            .await;
            return Err(err);
        }
        Ok(opened)
    }

    /// cladefs: places the cell directory at `path` on `host` at the placement whose fencing token
    /// is `token`.
    pub fn place_on(host: &crate::Host, path: impl AsRef<Path>, token: u64) -> Result<(), Error> {
        local_cell::place_host_on(host.local(), path.as_ref(), token, false).map_err(Error::new)
    }

    /// cladefs: places the cell directory at `path` on `host` at `token` and synchronously ensures
    /// the bucket head carries at least `token` before returning (doc-33, boards 16432, 16433,
    /// review 859 findings 5027, 5028).
    pub async fn place_bucket_on(
        host: &crate::Host,
        path: impl AsRef<Path>,
        token: u64,
        bucket: &Arc<bucket_cell::object_bucket::ObjectBucket>,
    ) -> Result<(), Error> {
        let path = path.as_ref();
        let (meta, hint) = host_fs::blocking_async(|| {
            local_cell::place_host_local_with_hint_on(host.local(), path, token, false)
        })
        .await
        .map_err(Error::new)?;
        if meta.version.is_none() {
            local_cell::upload::place_cell_on(
                host.local(),
                &**bucket,
                meta.cell,
                meta.bucket.as_deref(),
                hint,
                Some(crate::copies::at(path)),
                token,
            )
            .await
            .map_err(crate::bucket::failed)?;
        }
        Ok(())
    }

    /// cladefs: places the cell directory at `path` at the placement
    /// whose fencing token, its boot ID, is `token` (TASK-39.7).
    #[cfg(not(madsim))]
    pub fn place(path: impl AsRef<Path>, token: u64) -> Result<(), Error> {
        Self::place_on(crate::Host::process(), path, token)
    }

    /// cladefs: deletes the cell directory at `path` on `host`.
    pub async fn delete_on(
        host: &crate::Host,
        path: impl AsRef<Path>,
        bucket: Option<&bucket_cell::object_bucket::ObjectBucket>,
    ) -> Result<(), Error> {
        host_cell::delete_on(host, path.as_ref(), bucket, || crate::bucket::host_token_on(host))
            .await
    }

    /// cladefs: deletes the cell directory at `path` on `host`, returning [`host_cell::DeleteOutcome`]
    /// so callers can distinguish local removal of an unmarked directory from a bucket-side
    /// `ENOENT` that left the local directory intact (hotbed review 405 #2474).
    pub async fn delete_on_outcome(
        host: &crate::Host,
        path: impl AsRef<Path>,
        bucket: Option<&bucket_cell::object_bucket::ObjectBucket>,
    ) -> Result<host_cell::DeleteOutcome, Error> {
        let target = match bucket {
            Some(bucket) => host_cell::DeleteTarget::Bucket(Some(bucket)),
            None => host_cell::DeleteTarget::LocalOnly,
        };
        host_cell::delete_on_target(host, path.as_ref(), target, || {
            crate::bucket::host_token_on(host)
        })
        .await
    }

    /// cladefs: deletes the cell directory at `path`, which nothing has open.
    #[cfg(not(madsim))]
    pub async fn delete(
        path: impl AsRef<Path>,
        bucket: Option<&bucket_cell::object_bucket::ObjectBucket>,
    ) -> Result<(), Error> {
        Self::delete_on(crate::Host::process(), path, bucket).await
    }

    /// cladefs: the bucket the description of the cell directory at `path` names on `host`.
    #[cfg(not(madsim))]
    pub fn bucket_at_on(
        host: &crate::Host,
        path: impl AsRef<Path>,
    ) -> Result<Option<Arc<bucket_cell::object_bucket::ObjectBucket>>, Error> {
        host_cell::bucket_at_on(host, path.as_ref()).map_err(Error::new)
    }
}
