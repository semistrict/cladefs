// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The file system a cell lives in: a directory of the host's ([`HostDir`]), or of memory
//! ([`MemDir`](crate::MemDir)), which can simulate crashes.

use host_fs::OpenOptions;
use host_fs::OpenOptionsExt as _;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A file of a cell.
pub trait File: Send + Sync + 'static {
    /// Reads `buf.len()` bytes at `offset`. Bytes past the file's end read as zeros.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;

    /// Writes `buf` at `offset`.
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;

    /// cladefs: has the host write the `len` bytes at `offset` back to its disk, written through
    /// its page cache, and waits for them. A writer of a large file writes it back so, a piece at
    /// a time, as it writes, that it fills neither the cache nor the disk's queue at once (GCE
    /// r728, TASK-165.9). A host that writes back as it pleases does nothing.
    fn write_back(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }

    /// cladefs: has the host begin writing the `len` bytes at `offset` back to its disk, written
    /// through its page cache, waiting for none of it. A file written as a guest writes, as the
    /// open segment's raw file is, is written back so behind its writes, that the disk writes as
    /// they come rather than all at once (TASK-221). A host that writes back as it pleases does
    /// nothing.
    fn write_behind(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }

    /// The file's size.
    fn size(&self) -> io::Result<u64>;

    /// cladefs: gives the `len` bytes at `offset`, whole blocks, back to the host's disk, keeping
    /// the file's size: they read as zeros from now on (doc-25, TASK-698.2). An ephemeral cell's
    /// kept segments give back so the runs of the extents freed in them, which nothing reads again.
    /// A file that can't refuses (`Unsupported`), giving nothing back.
    fn punch(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// cladefs: truncates the file in place to `len` bytes, preserving bytes in `0..len`
    /// (board 16208). A file that can't refuses (`Unsupported`).
    fn truncate(&self, _len: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// cladefs: the bytes of the host's disk the file takes: its size, but for what [`File::punch`]
    /// gave back (doc-25, TASK-698.2), as its footprint counts it.
    fn allocated(&self) -> io::Result<u64> {
        self.size()
    }
}

/// cladefs: a file or directory a directory holds, as [`Dir::entries`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirFile {
    /// Its path in the directory.
    pub path: String,
    /// Its length, in bytes: nothing, for a directory.
    pub len: u64,
    /// cladefs: the bytes of the host's disk it takes, but for what was given back
    /// ([`File::punch`]): nothing, for a directory (doc-25, TASK-698.2).
    pub allocated: u64,
    /// Its inode, which its every name shares: nothing, for a directory.
    pub inode: u64,
    /// Whether it is a directory.
    pub dir: bool,
}

/// The directory a cell lives in, with what the cell needs of its file system: space for the data
/// its memory points to. Nothing in it is synced, as nothing reads it once the process that wrote
/// it is gone. Paths are relative to it: a file's name, or a subdirectory's and a file's, joined
/// by `/`. `""` is the directory itself.
pub trait Dir: Send + Sync + 'static {
    type File: File;

    /// Creates the file at `path`, which must not exist, for reading and writing. `data` says
    /// whether it holds extents, whose reads and writes are block-aligned, and which the host may
    /// keep out of its page cache.
    fn create(&self, path: &str, data: bool) -> io::Result<Self::File>;

    /// cladefs: writes `bytes` as the new file `path`, which holds no extents: plainly, not at
    /// once, for a directory nobody reads before its maker says it is whole.
    fn write_new(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        self.create(path, false)?.write_at(bytes, 0)
    }

    /// Opens the file at `path` for reading and writing; `data` as for `create`.
    fn open(&self, path: &str, data: bool) -> io::Result<Self::File>;

    /// Removes the file at `path`.
    fn remove(&self, path: &str) -> io::Result<()>;

    /// cladefs: renames the file at `from` to `to`, which is not there, at once. By default,
    /// unsupported.
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let _ = (from, to);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    /// cladefs: makes `to`, which is not there, another name of the file at `from`, which keeps its
    /// own (a hard link): what a segment framed in place is put among framed ones by, its raw name
    /// going once nothing reads it by that (TASK-310). By default, unsupported: segments are framed
    /// in copies then.
    fn link(&self, from: &str, to: &str) -> io::Result<()> {
        let _ = (from, to);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    /// Creates the directory at `path`.
    fn create_dir(&self, path: &str) -> io::Result<()>;

    /// The names of the files in the directory at `path`.
    fn list(&self, path: &str) -> io::Result<Vec<String>>;

    /// cladefs: every file and directory it holds, at any depth, but itself: what a cell's
    /// footprint counts as its first opening begins ([`crate::footprint`], TASK-539.4). By
    /// default, unsupported.
    fn entries(&self) -> io::Result<Vec<DirFile>> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    /// Takes the directory, held while its cell is open, or opened or deleted, counted in the
    /// process. cladefs: no other process takes a cell's directory: one extent daemon owns a
    /// host's disks, locking each disk's root as it boots (cladefsd's `disks`), and what else
    /// works on a cell does so through it (the user, 2026-11-26, board 14305); each cell's flock
    /// went, and the descriptor its lock held. A directory no other process sees takes nothing.
    fn take(&self) -> io::Result<()> {
        Ok(())
    }

    /// Lets the directory go, once taken ([`Dir::take`]).
    fn let_go(&self) {}

    /// cladefs: claims the directory's cell for one cell open in this process: what refuses a
    /// second opening of it, or its deletion while open, at once, rather than wait for itself
    /// (TASK-165.7). One claimed by a cell closing it waits for, a while: a cell let go of in
    /// this process closes on whatever thread drops it last, its last commits uploaded, which
    /// takes seconds on a busy host, and an opening of it then is no second opening (TASK-648). A
    /// directory no other opening sees claims nothing.
    fn claim(&self) -> io::Result<()> {
        Ok(())
    }

    /// cladefs: says the cell claimed is closing ([`Dir::claim`]): an opening of it waits for its
    /// claim to go, rather than fail.
    fn closing(&self) {}

    /// cladefs: lets the claim go, once claimed ([`Dir::claim`]).
    fn unclaim(&self) {}

    /// cladefs: prepares the file at `path` to be adopted by the host's part cache (`Cache::adopt`),
    /// returning its host filesystem path once any cached dirty pages are written back. Returns
    /// `Ok(None)` for a directory not on the host's filesystem. Callers that adopt the file must
    /// follow up with [`Dir::finish_give`].
    fn prepare_give(&self, path: &str) -> io::Result<Option<PathBuf>> {
        let _ = path;
        Ok(None)
    }

    /// cladefs: completes an adoption started with [`Dir::prepare_give`], dropping any cached
    /// pages and accounting for `path` once the file has been renamed out of the directory.
    fn finish_give(&self, path: &str) {
        let _ = path;
    }

    /// cladefs: whether the cell may do I/O in the directory on threads of its own, alongside its
    /// callers': framing a closed segment off the commit that closed it (TASK-41). Without, its
    /// callers' threads do all of it, one operation at a time, in an order their calls alone
    /// decide: as a directory needs that fails from a number of operations on, as a crash would,
    /// at the same version each time it is run ([`MemDir::serial`](crate::MemDir::serial), TASK-79.79).
    fn concurrent(&self) -> bool {
        true
    }

    /// cladefs: the disk the directory is on, whose counters its cell's files charge and whose
    /// governor admits its writes against (doc-22): none for a directory no disk counts.
    fn disk(&self) -> Option<&Arc<bucket_cell::host_disk::HostDisk>> {
        None
    }

    /// cladefs: the footprint its cell's files are counted in, if they are ([`crate::Metered`]).
    fn footprint(&self) -> Option<&Arc<crate::footprint::Footprint>> {
        None
    }

    /// cladefs: the host context owning this directory's locks, page cache, footprints, and
    /// uploaders, if it is a host directory ([`HostDir`]).
    fn host(&self) -> Option<&Arc<crate::Host>> {
        None
    }

    /// What its cell closed with that the cell's bucket lacks, by which its next opening in this process
    /// finds it, if anything ([`crate::Index`]).
    fn index(&self) -> Option<Arc<crate::Index>> {
        None
    }

    /// Has the directory's next opening go by `index`, or find nothing of a cell's in it, if `None`. By
    /// default, it always does.
    fn set_index(&self, index: Option<Arc<crate::Index>>) {
        let _ = index;
    }

    /// cladefs: per-directory ephemeral read pins shared across all openings of the same cell
    /// directory so that one opened again never punches a segment still pinned by an outstanding reader
    /// (board 15828, review 477 #3012).
    fn punch_pins(&self) -> Arc<crate::cell::PunchPins> {
        Arc::new(crate::cell::PunchPins::default())
    }
}

/// Maximum size of a backup peer's log of a segment's commits (board 9316).
pub const MAX_LOG_BYTES: u64 = 128 << 20;

/// Maximum size of a segment's raw file, and so of what a backup peer's records may say of one
/// (board 9316).
pub const MAX_RAW_SEGMENT_BYTES: u64 = 1 << 30;

/// Whether `err` says a file is not there.
pub(crate) fn not_found(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
}

/// A directory of the host's.
///
/// cladefs: every file of it bypasses the host's page cache (`O_DIRECT` on Linux, `F_NOCACHE` on
/// macOS), or is not opened: a file system that can't fails its openings (TASK-433.6). Its reads
/// and writes go by the blocks around them, from memory aligned to them (`bucket_cell::direct`), so
/// that no byte of a cell's is held in the host's page cache, a memory no budget of the process's
/// counts (TASK-433). Extents' files go through the process's page cache instead
/// ([`crate::pages`]): a write lands there and returns, the disk taking it later, coalesced, as the
/// host's page cache had it, a `WRITE` waiting for no disk, and what was written lately read back
/// from memory, as framings and commits copying extents read it (TASK-91.17, TASK-221, TASK-401);
/// and every opening of a file, by whatever name, shares its pages. A file removed drops its pages,
/// its dirty ones unwritten. Nothing of it is synced ([`Dir`]).
///
/// cladefs: its changes counted, as it makes them, in its cell's footprint ([`crate::Metered`],
/// TASK-539.4).
pub type HostDir = crate::Metered<crate::CachedDir<DiskDir>>;

/// cladefs: a file of a [`HostDir`]: one of its extents' files, through the process's page cache,
/// or any other, read and written as it is ([`DiskFile`]); its writes counted.
pub type HostFile = crate::MeteredFile<crate::CachedFile<DiskFile>>;

impl HostDir {
    /// The directory at `path` on `host`, which exists, its extents' files through `host`'s page
    /// cache ([`crate::Host::pages`]). Its files are opened bypassing the host's page cache, or
    /// not at all: a file system that refuses to fails their openings (`InvalidInput`), never
    /// falling back to the host's cache, a second memory (TASK-433, TASK-433.6).
    /// cladefs: its changes counted in its cell's footprint on `host`.
    pub fn new_on(host: &Arc<crate::Host>, path: &Path) -> io::Result<Self> {
        Self::on_host(host, DiskDir::new_on(host, path)?, host.pages().clone())
    }

    /// The directory at `path` on the process's default host outside `madsim` ([`HostDir::new_on`]).
    #[cfg(not(madsim))]
    pub fn new(path: &Path) -> io::Result<Self> {
        Self::new_on(crate::Host::process(), path)
    }

    /// `dir` on `host`, its extents' files through `cache`, its changes counted in its cell's
    /// footprint.
    pub fn on_host(
        host: &Arc<crate::Host>,
        dir: DiskDir,
        cache: Arc<crate::pages::PageCache>,
    ) -> io::Result<Self> {
        let footprint = dir.footprint_on(host)?;
        Self::over(crate::CachedDir::over(dir, cache), footprint)
    }

    /// `dir`, its extents' files through `cache`, its changes counted in its cell's footprint on
    /// `dir`'s host.
    pub fn on(dir: DiskDir, cache: Arc<crate::pages::PageCache>) -> io::Result<Self> {
        let host = Arc::clone(&dir.host);
        Self::on_host(&host, dir, cache)
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        &self.under().under().path
    }
}

/// cladefs: a directory of the host's, its files bypassing the host's page cache: what a
/// [`HostDir`] holds its extents' files in a page cache of the process's over.
pub struct DiskDir {
    host: Arc<crate::Host>,
    path: PathBuf,
    /// The directory, open, so that no other is given its inode while this is used.
    _pinned: host_fs::File,
    /// The directory's device and inode, fixed while it is `_pinned`.
    id: DirId,
    /// cladefs: the disk of its filesystem (doc-22).
    disk: Arc<bucket_cell::host_disk::HostDisk>,
}

impl DiskDir {
    /// The identity pinned by the open directory handle.
    pub(crate) fn identity(&self) -> DirId {
        self.id
    }

    /// Register this handle in the host's ledger without attaching a page cache.
    pub(crate) fn footprint_on(
        &self,
        host: &crate::Host,
    ) -> io::Result<Arc<crate::footprint::Footprint>> {
        crate::footprint::of_host_on(host, &self.path, self.id, &self.disk)
    }

    /// The directory at `path` on `host`, which exists.
    pub fn new_on(host: &Arc<crate::Host>, path: &Path) -> io::Result<Self> {
        use host_fs::MetadataExt as _;
        let pinned = host_fs::File::open(path)?;
        let metadata = pinned.metadata()?;
        let id = (metadata.dev(), metadata.ino());
        let disk = bucket_cell::host_disk::HostDisk::of_on(host.bucket(), path)?;
        Ok(Self { host: Arc::clone(host), path: path.to_owned(), _pinned: pinned, id, disk })
    }

    /// The directory at `path` on the process's default host outside `madsim`
    /// ([`DiskDir::new_on`]).
    #[cfg(not(madsim))]
    pub fn new(path: &Path) -> io::Result<Self> {
        Self::new_on(crate::Host::process(), path)
    }

    /// `file`, opened at `path`, bypassing the host's page cache, or refused, naming it, if its
    /// file system refuses that (`InvalidInput`, [`bucket_cell::direct::bypass`]).
    fn file(&self, path: &str, file: host_fs::File) -> io::Result<DiskFile> {
        use host_fs::MetadataExt as _;
        bucket_cell::direct::bypass(&file, &self.path.join(path))?;
        let meta = file.metadata()?;
        let inode = (meta.dev(), meta.ino());
        let tail = self.host.dirs.file_tail(inode);
        Ok(DiskFile { host: Arc::clone(&self.host), inode, file, tail: Some(tail) })
    }
}

impl Dir for DiskDir {
    type File = DiskFile;

    fn create(&self, path: &str, _data: bool) -> io::Result<DiskFile> {
        let full = self.path.join(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(&full)?;
        match self.file(path, file) {
            Ok(file) => Ok(file),
            Err(err) => {
                // Remove the empty inode we exclusively created if direct-I/O setup fails so
                // `create` never leaks an orphan file (review 470 #2975).
                let _ = host_fs::remove_file(&full);
                Err(err)
            }
        }
    }

    fn open(&self, path: &str, _data: bool) -> io::Result<DiskFile> {
        let full = self.path.join(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&full)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", full.display()),
            ));
        }
        self.file(path, file)
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        host_fs::remove_file(self.path.join(path))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        host_fs::rename(self.path.join(from), self.path.join(to))
    }

    fn link(&self, from: &str, to: &str) -> io::Result<()> {
        host_fs::hard_link(self.path.join(from), self.path.join(to))
    }

    fn entries(&self) -> io::Result<Vec<DirFile>> {
        use host_fs::MetadataExt as _;
        let mut found = Vec::new();
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            for entry in host_fs::read_dir(self.path.join(&dir))? {
                let entry = entry?;
                let name = entry.file_name().into_string().map_err(|name| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("{name:?} isn't UTF-8"))
                })?;
                let path = if dir.is_empty() { name } else { format!("{dir}/{name}") };
                let metadata = entry.metadata()?;
                if metadata.is_dir() {
                    dirs.push(path.clone());
                    found.push(DirFile { path, len: 0, allocated: 0, inode: 0, dir: true });
                } else {
                    let (len, inode) = (metadata.len(), metadata.ino());
                    let allocated = metadata.blocks() * 512;
                    found.push(DirFile { path, len, allocated, inode, dir: false });
                }
            }
        }
        Ok(found)
    }

    fn create_dir(&self, path: &str) -> io::Result<()> {
        host_fs::create_dir(self.path.join(path))
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in host_fs::read_dir(self.path.join(path))? {
            let name = entry?.file_name();
            names.push(name.into_string().map_err(|name| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{name:?} isn't UTF-8"))
            })?);
        }
        Ok(names)
    }

    fn prepare_give(&self, path: &str) -> io::Result<Option<PathBuf>> {
        Ok(Some(self.path.join(path)))
    }

    /// Takes the directory, counted, each `HostDir` of it taking it once: what is taken in this
    /// process another opening of it here shares, as a cell's uploader stopping, which holds it
    /// ([`LocalCell::hold_dir`](crate::LocalCell::hold_dir)), and its cell's next opening do;
    /// which cell is open here, its claim says ([`Dir::claim`], TASK-165.7). No other process's
    /// taking is waited for: none takes it (see [`Dir::take`]).
    fn take(&self) -> io::Result<()> {
        self.host.dirs.take_id(self.id);
        Ok(())
    }

    fn let_go(&self) {
        self.host.dirs.let_go_id(self.id);
    }

    fn claim(&self) -> io::Result<()> {
        self.host.dirs.claim_id(self.id)
    }

    fn closing(&self) {
        if let Some(closing) = self.host.dirs.claimed.lock().unwrap().get_mut(&self.id) {
            *closing = true;
        }
    }

    fn unclaim(&self) {
        self.host.dirs.unclaim_id(self.id);
    }

    fn disk(&self) -> Option<&Arc<bucket_cell::host_disk::HostDisk>> {
        Some(&self.disk)
    }

    fn host(&self) -> Option<&Arc<crate::Host>> {
        Some(&self.host)
    }

    fn punch_pins(&self) -> Arc<crate::cell::PunchPins> {
        self.host.dirs.punch_pins(self.id)
    }
}

/// cladefs: per-host table of taken directory locks and open/closing cell claims, owned by
/// [`crate::Host`].
pub(crate) struct Locks {
    /// The directories this host has taken ([`Dir::take`]), by their devices and inodes: how
    /// many takings of each.
    taken: Mutex<BTreeMap<DirId, usize>>,
    /// The directories whose cells this host has open ([`Dir::claim`]), and whether closing.
    claimed: Mutex<BTreeMap<DirId, bool>>,
    /// Woken as a claim goes ([`Dir::unclaim`]), for openings waiting for a cell closing.
    unclaimed: std::sync::Condvar,
    /// Said as a claim goes ([`Dir::unclaim`]), for async waits ([`closed_on`]).
    unclaimed_event: event_listener::Event,
    /// Per-directory ephemeral read pins shared across openings of a directory on this host so
    /// one opened again never punches a segment still held by an active reader or
    /// [`crate::LocatedParts`] (board 15828, review 477 #3012).
    punch_pins: Mutex<BTreeMap<DirId, std::sync::Weak<crate::cell::PunchPins>>>,
    /// Per-inode direct-I/O tail cache and write/truncate serializer shared across all sibling
    /// [`DiskFile`] handles to the same `(dev, ino)` on this host (review 702 #4358, review 705
    /// #4378).
    file_tails: Mutex<BTreeMap<DirId, std::sync::Weak<Mutex<bucket_cell::direct::Tail>>>>,
}

impl Locks {
    pub(crate) fn new() -> Self {
        Self {
            taken: Mutex::new(BTreeMap::new()),
            claimed: Mutex::new(BTreeMap::new()),
            unclaimed: std::sync::Condvar::new(),
            unclaimed_event: event_listener::Event::new(),
            punch_pins: Mutex::new(BTreeMap::new()),
            file_tails: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn file_tail(&self, id: DirId) -> Arc<Mutex<bucket_cell::direct::Tail>> {
        let mut tails = self.file_tails.lock().unwrap();
        if let Some(tail) = tails.get(&id).and_then(std::sync::Weak::upgrade) {
            return tail;
        }
        tails.retain(|_, weak| weak.strong_count() > 0);
        let tail = Arc::new(Mutex::new(bucket_cell::direct::Tail::default()));
        tails.insert(id, Arc::downgrade(&tail));
        tail
    }

    pub(crate) fn punch_pins(&self, id: DirId) -> Arc<crate::cell::PunchPins> {
        let mut pins = self.punch_pins.lock().unwrap();
        if let Some(existing) = pins.get(&id).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        pins.retain(|_, weak| weak.strong_count() > 0);
        let created = Arc::new(crate::cell::PunchPins::default());
        pins.insert(id, Arc::downgrade(&created));
        created
    }

    pub(crate) fn take_id(&self, id: DirId) {
        *self.taken.lock().unwrap().entry(id).or_default() += 1;
    }

    pub(crate) fn let_go_id(&self, id: DirId) {
        let mut taken = self.taken.lock().unwrap();
        let Some(count) = taken.get_mut(&id) else { return };
        *count -= 1;
        if *count == 0 {
            taken.remove(&id);
        }
    }

    pub(crate) fn claim_id(&self, id: DirId) -> io::Result<()> {
        let mut claimed = closed_in(self, self.claimed.lock().unwrap(), id)?;
        if claimed.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "this process has the cell open",
            ));
        }
        claimed.insert(id, false);
        Ok(())
    }

    pub(crate) fn unclaim_id(&self, id: DirId) {
        self.claimed.lock().unwrap().remove(&id);
        self.unclaimed.notify_all();
        self.unclaimed_event.notify(usize::MAX);
    }
}

/// cladefs: `claimed`, `locks.claimed` locked, once no cell of the directory `id` is closing on
/// this host, which it waits for a while ([`CLOSING_WAIT`]): `WouldBlock` if one still is.
fn closed_in<'a>(
    locks: &'a Locks,
    mut claimed: std::sync::MutexGuard<'a, BTreeMap<DirId, bool>>,
    id: DirId,
) -> io::Result<std::sync::MutexGuard<'a, BTreeMap<DirId, bool>>> {
    let deadline = std::time::Instant::now() + CLOSING_WAIT;
    while claimed.get(&id) == Some(&true) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "this process is still closing the cell",
            ));
        }
        fail::fail_point!("dir::claim_waits");
        // cladefs: never under madsim, where an opening of a cell waits for its close first,
        // holding no thread ([`closed_on`]), then claims it, awaiting nothing between (doc-24,
        // TASK-685.3). The wait stays for what claims from a thread of its own, an outermost
        // entry's (board 2946): the sync openings, `LocalCell::recover` and what opens over it,
        // which tests and tools call as they are, have no `closed` to await first; and off madsim
        // a cell another thread begins closing between an opening's `closed` and its claim is
        // waited for here, rather than refused as one open.
        crate::blocks!("an opening, waiting for a cell of its directory closing in the process");
        claimed = locks.unclaimed.wait_timeout(claimed, left).unwrap().0;
    }
    Ok(claimed)
}

async fn wait_dir_claim_on(
    host: &crate::Host,
    path: &Path,
    still_claimed: impl Fn(Option<&bool>) -> bool,
    timeout_msg: &'static str,
) -> io::Result<()> {
    use host_fs::MetadataExt as _;
    let metadata = match host_fs::aio::metadata(path).await {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let id = (metadata.dev(), metadata.ino());
    let wait = async {
        loop {
            let notified = host.dirs.unclaimed_event.listen();
            if !still_claimed(host.dirs.claimed.lock().unwrap().get(&id)) {
                return;
            }
            fail::fail_point!("dir::claim_waits");
            notified.await;
        }
    };
    tokio::time::timeout(CLOSING_WAIT, wait)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, timeout_msg))
}

/// cladefs: returns once no cell of the directory at `path` is closing on `host`, waiting
/// for one that is a while, as an opening of it does ([`Dir::claim`]), holding no thread:
/// `WouldBlock` if it still is. What reads in the bucket what a cell's close uploads, a fork of a
/// version its closing cell made, say, waits for the close so (TASK-644); and an opening of the
/// cell, first, so that its claim finds none closing (doc-24). Nothing at `path`, nothing closes
/// there.
pub async fn closed_on(host: &crate::Host, path: &Path) -> io::Result<()> {
    wait_dir_claim_on(
        host,
        path,
        |entry| entry == Some(&true),
        "this process is still closing the cell",
    )
    .await
}

/// cladefs: returns once no cell of the directory at `path` is claimed on `host` (neither open nor
/// closing), waiting up to [`CLOSING_WAIT`] for any in-flight close to release its directory claim
/// (board 11530): closes the window between `Arc::into_inner` dropping the handle and
/// `LocalCell::close` calling `closing()`. Nothing at `path`, nothing claimed there.
pub async fn unclaimed_on(host: &crate::Host, path: &Path) -> io::Result<()> {
    wait_dir_claim_on(host, path, |entry| entry.is_some(), "this process still holds the cell")
        .await
}

/// Delegates pass-through [`Dir`] methods to `self.shared.dir` in directory wrappers (`CachedDir`,
/// `MeteredDir`).
macro_rules! delegate_dir_passthrough {
    () => {
        fn claim(&self) -> io::Result<()> {
            self.shared.dir.claim()
        }

        fn closing(&self) {
            self.shared.dir.closing()
        }

        fn unclaim(&self) {
            self.shared.dir.unclaim()
        }
    };
}

pub(crate) use delegate_dir_passthrough;

/// cladefs: how long an opening waits for a cell of its directory closing in this process
/// (TASK-648): a close uploads its last commits, seconds on a busy host.
const CLOSING_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// A directory's device and inode, which name it however a path names it.
type DirId = (u64, u64);

/// cladefs: a file of the host's disk, bypassing its page cache ([`DiskDir`]): read and written by
/// the blocks around what is asked, from memory aligned to them, the block ending the last write
/// held, so that an append reads nothing back (`bucket_cell::direct`, TASK-433).
/// Sibling handles to the same inode share one per-inode `tail` mutex so overlapping writes and
/// truncates stay strictly serialized (review 705 #4378).
pub struct DiskFile {
    host: Arc<crate::Host>,
    inode: DirId,
    file: host_fs::File,
    tail: Option<Arc<Mutex<bucket_cell::direct::Tail>>>,
}

impl DiskFile {
    fn tail_lock(&self) -> std::sync::MutexGuard<'_, bucket_cell::direct::Tail> {
        self.tail.as_ref().expect("DiskFile alive").lock().unwrap()
    }
}

impl Drop for DiskFile {
    fn drop(&mut self) {
        let mut tails =
            self.host.dirs.file_tails.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tail) = self.tail.take() {
            let ptr = Arc::as_ptr(&tail);
            drop(tail);
            if tails
                .get(&self.inode)
                .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), ptr) && weak.strong_count() == 0)
            {
                tails.remove(&self.inode);
            }
        }
    }
}

impl HostFile {
    /// cladefs: the host's file under the page cache and the counting: for tests that refuse its
    /// descriptor's system calls.
    pub fn host_file(&self) -> &host_fs::File {
        &self.under().under().file
    }
}

impl File for DiskFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        bucket_cell::direct::read_at(&self.file, buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut tail = self.tail_lock();
        bucket_cell::direct::write_at(&self.file, &mut tail, buf, offset)
    }

    /// Taken as no write is in flight: a write of part of a block writes it whole, the file cut
    /// back after, which a size taken between would see past the file's end. Also hides any
    /// temporary direct-I/O padding whose trailing `set_len` failed and is awaiting retry.
    fn size(&self) -> io::Result<u64> {
        let tail = self.tail_lock();
        Ok(tail.logical_len(self.file.metadata()?.len()))
    }

    /// Held as no write is in flight, as [`DiskFile::size`] is: clears the shared per-inode
    /// direct-I/O tail cache atomically under `tail_lock` before punching so sibling handles
    /// cannot restore pre-punch bytes during a partial-block write (review 713).
    fn punch(&self, offset: u64, len: u64) -> io::Result<()> {
        let mut tail = self.tail_lock();
        tail.clear();
        host_fs::punch_hole(&self.file, offset, len)
    }

    /// Serialized per-inode with all sibling [`DiskFile`] writes, clearing the shared direct-I/O
    /// tail cache atomically with `set_len` so neither concurrent nor subsequent sibling writes
    /// can resurrect truncated bytes (board 16208, review 702 #4358, review 705 #4378).
    fn truncate(&self, len: u64) -> io::Result<()> {
        let mut tail = self.tail_lock();
        tail.clear();
        self.file.set_len(len)?;
        tail.clear_pending_len();
        Ok(())
    }

    fn allocated(&self) -> io::Result<u64> {
        use host_fs::MetadataExt as _;
        let _writes = self.tail_lock();
        Ok(self.file.metadata()?.blocks() * 512)
    }
}
