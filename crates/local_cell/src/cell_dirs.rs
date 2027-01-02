// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what each of a host's cell directories is ([`CellDir`]): the cell in it, and whether it
//! is being made, whole, or being removed. Only the host's memory says it. Every cell directory was
//! made by the process that has it, as each run of a daemon has a directory of its own and clears
//! those of the runs before it unread: so no file says what a directory is, nothing is synced to
//! say it, and nothing works it out from the files there.
//!
//! A directory is at one stage at a time ([`Stage`]), and goes through them in order:
//!
//! - [`Stage::Making`], from before it is made until its maker says that its cell is whole
//!   ([`MakingDir`]): no one but its maker opens it.
//! - [`Stage::Made`]: openings find its cell.
//! - [`Stage::Removing`], from when its cell is deleted, moved away, or given up by its maker, until
//!   the last of its files is gone ([`clear_dir_on`]), which may take several tries: nothing finds a
//!   cell there, and none is made there.

use crate::cell::{ClaimedReadOnly, LocalCell, Recovering, Unmade};
use crate::dir::HostDir;
use crate::footprint::PinnedDir;
use crate::host::Host;
use crate::layout::Description;
use crate::sync::{Mutex, MutexGuard};
use anyhow::{Context as _, Error};
use bucket_cell::cell::Kind;
use bucket_cell::lifecycle::UnmadeHead;
use extent_frame::segment::CellId;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

#[cfg(all(test, feature = "shuttle"))]
mod shuttle_tests;

/// The cell in a cell directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Described {
    pub cell: CellId,
    /// The size of the blocks its extents are read and written in.
    pub block_size: u32,
    /// The capacity it has until a commit sets one.
    pub capacity: u64,
    /// The URL of the bucket it is kept in: none of a cell in memory, a test's.
    pub bucket: Option<String>,
    /// Its kind, if it is kept in a bucket (TASK-364, doc-20).
    pub kind: Option<Kind>,
    /// The version of its cell it is at, if it is one: its cell's state at the version, which
    /// nothing writes (doc-18, TASK-476).
    pub version: Option<u64>,
    /// Whether it is an ephemeral cell (doc-25, TASK-698.2): kept on this host's disk alone, its
    /// closed segments raw, recovered from its local checkpoint ([`crate::LocalCheckpoint`]).
    pub ephemeral: bool,
    /// The fencing token of its placement, if it was placed (TASK-39.7), which takes its head.
    pub token: Option<u64>,
}

impl Described {
    /// A cell of `kind` as `description` describes it, kept in the bucket at `bucket`, and not placed
    /// yet.
    pub fn kept(description: Description, bucket: &str, kind: Kind) -> Self {
        Self { bucket: Some(bucket.to_owned()), kind: Some(kind), ..description.into() }
    }

    /// Its block size, its capacity, and its ID.
    pub fn description(&self) -> Description {
        let Self { block_size, capacity, cell, .. } = *self;
        Description { block_size, capacity, cell }
    }
}

/// A cell kept in no bucket.
impl From<Description> for Described {
    fn from(Description { block_size, capacity, cell }: Description) -> Self {
        Self {
            cell,
            block_size,
            capacity,
            bucket: None,
            kind: None,
            version: None,
            ephemeral: false,
            token: None,
        }
    }
}

/// How far a cell directory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Its maker is making it still ([`MakingDir`]).
    Making {
        /// The head its making made in the cell's bucket, or is about to, if any: what goes too if
        /// the making fails ([`MakingDir::owns`]).
        owns: Option<UnmadeHead>,
    },
    /// Its cell is whole.
    Made,
    /// It is being removed, and holds no cell any more.
    Removing {
        /// The head that is to be ended in the cell's bucket before its files go, if any: what a
        /// making that failed owned, and no one else does.
        owes: Option<UnmadeHead>,
    },
}

/// What a cell directory is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellDir {
    /// The cell in it; the one that was, while it is removed.
    pub described: Described,
    pub stage: Stage,
}

/// What a host's cell directories are.
pub(crate) struct CellDirs(Mutex<Dirs>);

/// By the directories' keys ([`crate::by_dir::key`]).
#[derive(Default)]
struct Dirs {
    dirs: BTreeMap<PathBuf, CellDir>,
    /// The same directories by their cells: a hand-over has a cell in two for a while.
    of_cells: BTreeSet<(CellId, PathBuf)>,
    /// Those whose files a [`Clearing`] is removing.
    clearing: BTreeSet<PathBuf>,
}

impl CellDirs {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(Dirs::default()))
    }

    fn lock(&self) -> MutexGuard<'_, Dirs> {
        // Each change is one of one entry, which a panic leaves whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the directory of the key `key` is, if anything.
    pub(crate) fn get(&self, key: &Path) -> Option<CellDir> {
        self.lock().dirs.get(key).cloned()
    }

    /// Has `dir` be what the directory of the key `key` is: `EEXIST`, and nothing changed, if it is
    /// something already.
    fn insert(&self, key: &Path, dir: CellDir) -> io::Result<()> {
        let mut of = self.lock();
        let Dirs { dirs, of_cells, .. } = &mut *of;
        let Entry::Vacant(vacant) = dirs.entry(key.to_owned()) else {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        };
        of_cells.insert((dir.described.cell, key.to_owned()));
        vacant.insert(dir);
        Ok(())
    }

    fn forget(&self, key: &Path) {
        let mut of = self.lock();
        if let Some(CellDir { described, .. }) = of.dirs.remove(key) {
            of.of_cells.remove(&(described.cell, key.to_owned()));
        }
    }

    /// What `change` makes of what the directory of the key `key` is, if it is anything.
    fn change<T>(&self, key: &Path, change: impl FnOnce(&mut CellDir) -> T) -> Option<T> {
        self.lock().dirs.get_mut(key).map(change)
    }

    /// Has the caller alone clear the directory of the key `key`, which is being removed: none if it
    /// is nothing any more. `EBUSY` if a cell is there, or was, and its head is to end first;
    /// `EAGAIN` while another clears it.
    fn clearing<'a>(&'a self, key: &'a Path) -> io::Result<Option<Clearing<'a>>> {
        let mut of = self.lock();
        match of.dirs.get(key).map(|dir| dir.stage) {
            None => return Ok(None),
            Some(Stage::Removing { owes: None }) => {}
            Some(Stage::Making { .. } | Stage::Made | Stage::Removing { owes: Some(_) }) => {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
        }
        if !of.clearing.insert(key.to_owned()) {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        Ok(Some(Clearing { dirs: self, key }))
    }
}

/// A directory whose files are being removed, by one removal at a time ([`CellDirs::clearing`]): it
/// is being removed until they are gone, so that no cell is made there before, whose files one of two
/// would take.
struct Clearing<'a> {
    dirs: &'a CellDirs,
    key: &'a Path,
}

impl Clearing<'_> {
    /// The directory is gone, and nothing from now on.
    fn gone(self) {
        self.dirs.forget(self.key);
    }
}

impl Drop for Clearing<'_> {
    fn drop(&mut self) {
        self.dirs.lock().clearing.remove(self.key);
    }
}

/// cladefs: the error of asking for the cell in a directory that has none, or whose cell is being
/// removed: not that of a file of a cell's missing, which is a cell damaged.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no cell is at {}", .0.display())]
pub struct NoCell(PathBuf);

fn no_cell(path: &Path) -> Error {
    NoCell(path.to_owned()).into()
}

/// cladefs: the error of placing a cell at a placement before the one it is at
/// ([`Host::place`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the cell is placed at token {placed}, later than {token}")]
pub struct PlacedLater {
    /// The token of the placement the cell is at.
    pub placed: u64,
    /// The token it was to be placed at.
    pub token: u64,
}

impl Host {
    /// What `of` gives of the directory at `path`, by its key: `path` as it is spelled, which is
    /// what a daemon's paths are, asking the disk nothing; else what the disk says it is.
    fn by_key<T>(&self, path: &Path, of: impl Fn(&Path) -> Option<T>) -> Option<T> {
        of(path).or_else(|| {
            let key = crate::by_dir::key(path);
            (key != path).then(|| of(&key)).flatten()
        })
    }

    /// What the cell directory at `path` is: none if there is none, or the last of its files is
    /// gone.
    pub fn cell_dir(&self, path: &Path) -> Option<CellDir> {
        self.by_key(path, |key| self.cell_dirs.get(key))
    }

    /// The cell in the directory at `path`, or being made there, if one is: none where one is being
    /// removed.
    pub fn cell_at(&self, path: &Path) -> Option<Described> {
        let CellDir { described, stage } = self.cell_dir(path)?;
        (!matches!(stage, Stage::Removing { .. })).then_some(described)
    }

    /// The cell in the directory at `path`, whole: [`Unmade`] if it is being made still, [`NoCell`]
    /// if there is none.
    pub fn whole_cell_at(&self, path: &Path) -> Result<Described, Error> {
        match self.cell_dir(path) {
            Some(CellDir { described, stage: Stage::Made }) => Ok(described),
            Some(CellDir { stage: Stage::Making { .. }, .. }) => Err(Unmade.into()),
            Some(CellDir { stage: Stage::Removing { .. }, .. }) | None => Err(no_cell(path)),
        }
    }

    /// What the cell directories below the directory of the canonical path `dir` are, at any depth,
    /// in their paths' order.
    pub fn cell_dirs_in(&self, dir: &Path) -> Vec<(PathBuf, CellDir)> {
        let of = self.cell_dirs.lock();
        let below = of.dirs.range(dir.to_owned()..).take_while(|(key, _)| key.starts_with(dir));
        below.map(|(key, dir)| (key.clone(), dir.clone())).collect()
    }

    /// The canonical paths of the directories that `cell` is in, or is being made in: of none that is
    /// being removed.
    pub fn cell_dirs_of(&self, cell: CellId) -> Vec<PathBuf> {
        let of = self.cell_dirs.lock();
        let its = of.of_cells.range((cell, PathBuf::new())..).take_while(|(of, _)| *of == cell);
        let there = |key: &&PathBuf| {
            (of.dirs.get(*key)).is_some_and(|dir| !matches!(dir.stage, Stage::Removing { .. }))
        };
        its.map(|(_, key)| key).filter(there).cloned().collect()
    }

    /// The cell directories being removed, by their canonical paths: some may have failed to go, and
    /// are to be tried again.
    pub fn removals(&self) -> Vec<PathBuf> {
        let of = self.cell_dirs.lock();
        let removing = |dir: &CellDir| matches!(dir.stage, Stage::Removing { .. });
        of.dirs.iter().filter(|(_, dir)| removing(dir)).map(|(key, _)| key.clone()).collect()
    }

    /// From now on no cell is in the directory at `path`, whose cell was deleted or moved away, and
    /// `owes` is the head to end in its bucket before its files go, if its maker found only now that
    /// it is no good. Its files are the caller's to remove ([`clear_dir_on`]). Nothing, if no whole
    /// cell is there.
    pub fn begin_removal(&self, path: &Path, owes: Option<UnmadeHead>) {
        let removed = |key: &Path| {
            self.cell_dirs.change(key, |dir| match dir.stage {
                Stage::Made => {
                    dir.stage = Stage::Removing { owes };
                    Some(key.to_owned())
                }
                Stage::Making { .. } | Stage::Removing { .. } => None,
            })
        };
        if let Some(key) = self.by_key(path, removed).flatten() {
            self.left(&key);
        }
    }

    /// `head`, which the removal of the directory at `path` owed its cell's bucket, is ended, or is
    /// another's: its files may go. Nothing, if it is not what the removal there owes.
    pub fn head_ended(&self, path: &Path, head: UnmadeHead) {
        self.by_key(path, |key| {
            self.cell_dirs.change(key, |dir| {
                if dir.stage == (Stage::Removing { owes: Some(head) }) {
                    dir.stage = Stage::Removing { owes: None };
                }
            })
        });
    }

    /// Forgets what this host keeps of the cell of the directory of the key `key`, which is there no
    /// more: that its bucket may lack commits of it, that it closed short of some, or what a
    /// hand-over brought of it.
    fn left(&self, key: &Path) {
        self.unuploaded.remove(key);
        self.lost.remove(key);
        self.brought.remove(key);
    }

    /// Has the cell of the directory of the key `key` be at the placement whose fencing token is
    /// `token`: [`PlacedLater`], and nothing changed, if a later one has it. A control plane's late
    /// call is not to have the cell's own copy taken for an older one, which opens nowhere, and which
    /// the hand-over away from that placement removes (board 20470).
    pub(crate) fn placed(&self, key: &Path, token: u64) -> Result<Described, Error> {
        let placed = self.cell_dirs.change(key, |dir| match (dir.stage, dir.described.token) {
            (Stage::Removing { .. }, _) => None,
            (_, Some(placed)) if placed > token => Some(Err(PlacedLater { placed, token })),
            _ => {
                dir.described.token = Some(token);
                Some(Ok(dir.described.clone()))
            }
        });
        Ok(placed.flatten().ok_or_else(|| no_cell(key))??)
    }

    /// cladefs: places the cell in the directory at `path`, which no one has open, at `token`
    /// (TASK-39.7), and returns what it is from then on; and the taking its last opening here left,
    /// if any, and whether it is reopenable without a new epoch, for the caller to raise its token
    /// in the bucket, or let go. [`PlacedLater`] if a later placement has it; `WouldBlock` while it
    /// is open ([`place_open_cell`] places it then).
    pub fn place(
        &self,
        path: &Path,
        token: u64,
    ) -> Result<(Described, Option<(bucket_cell::head::Held, bool)>), Error> {
        let placing = || -> Result<_, Error> {
            self.cell_at(path).ok_or_else(|| no_cell(path))?;
            let claimed = Claimed::at(self, path)?.ok_or_else(|| no_cell(path))?;
            let described = self.placed(&crate::by_dir::key(path), token)?;
            drop(claimed);
            Ok(described)
        };
        let described = crate::upload::blocking(placing)
            .with_context(|| format!("placing {}", path.display()))?;
        let left = self.takings.take_for_place(described.cell, described.bucket.as_deref());
        Ok((described, left))
    }
}

/// cladefs: places an already-open `cell` on `host` at `token`, and drops any taking of a lower one
/// that its openings there left. [`PlacedLater`] if a later placement has it.
pub fn place_open_cell(
    host: &Host,
    cell: &LocalCell<HostDir>,
    token: u64,
) -> Result<Described, Error> {
    let described =
        host.placed(cell.dir().footprint().path().unwrap_or(cell.dir().path()), token)?;
    host.takings.invalidate_below(described.cell, described.bucket.as_deref(), token);
    Ok(described)
}

/// Opens the cell in the directory at `path` on `host` for an opening, its write-ahead log recovered
/// ([`LocalCell::recover`]): [`Unmade`] if its maker is making it still, [`NoCell`] if there is none.
pub fn recover_host_on(host: &Arc<Host>, path: &Path) -> Result<Recovering<HostDir>, Error> {
    // Asked before the directory is claimed too, so that looking for a cell that isn't there keeps no
    // removal off it.
    host.whole_cell_at(path)?;
    LocalCell::recover_as(HostDir::new_on(host, path)?, || host.whole_cell_at(path))
}

/// Claims the cell in the directory at `path` on `host` to be looked at, strictly read-only
/// ([`LocalCell::claim_read_only`]), refused as [`recover_host_on`] refuses.
pub fn claim_host_read_only_on(
    host: &Arc<Host>,
    path: &Path,
) -> Result<ClaimedReadOnly<HostDir>, Error> {
    host.whole_cell_at(path)?;
    LocalCell::claim_read_only(HostDir::new_on(host, path)?, || host.whole_cell_at(path))
}

/// cladefs: the local checkpoint of the ephemeral cell at `path` on `host`, if it is one (doc-25,
/// TASK-698.3): what deleting it reads its reference of.
pub fn host_local_checkpoint_on(
    host: &Arc<Host>,
    path: &Path,
) -> Result<Option<crate::LocalCheckpoint>, Error> {
    if !host.cell_at(path).ok_or_else(|| no_cell(path))?.ephemeral {
        return Ok(None);
    }
    crate::LocalCheckpoint::read(&HostDir::new_on(host, path)?).map(Some)
}

/// A cell directory being made, by whoever has this: no one else opens it until its maker says that
/// its cell is whole ([`MakingDir::made`]). Dropped before that, as a making that fails drops it, or
/// one whose caller gives up, it is being removed from then on, and its removal owes what the making
/// owned.
pub struct MakingDir {
    host: Arc<Host>,
    /// Its path, as its maker spells it.
    path: PathBuf,
    key: PathBuf,
}

impl MakingDir {
    /// Begins making the cell `described` at `path` on `host`, in a new directory: `EEXIST` if
    /// anything is there, or what was isn't all gone yet.
    pub fn begin(host: &Arc<Host>, path: &Path, described: Described) -> io::Result<Self> {
        let key = crate::by_dir::key(path);
        let making = CellDir { described, stage: Stage::Making { owns: None } };
        host.cell_dirs.insert(&key, making)?;
        // sync host_fs: one `mkdir`, on a thread told that it blocks.
        if let Err(err) = crate::upload::blocking(|| host_fs::create_dir(path)) {
            // Nothing of it is there: what may be is another's.
            host.cell_dirs.forget(&key);
            return Err(err);
        }
        Ok(Self { host: host.clone(), path: path.to_owned(), key })
    }

    /// Its path, as its maker spells it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The cell being made.
    pub fn described(&self) -> Described {
        self.host.cell_dirs.get(&self.key).expect("a directory being made is its maker's").described
    }

    /// Notes that the making made a head of the cell in its bucket, `head`, or is about to ask for
    /// one that no one else's can be taken for: to be said before it may land, so that a making given
    /// up meanwhile leaves none behind.
    pub fn owns(&self, head: UnmadeHead) {
        self.host.cell_dirs.change(&self.key, |dir| {
            dir.stage = Stage::Making { owns: Some(head) };
        });
    }

    /// Makes the directory the cell's, whose files `extra` makes first, if it has any.
    pub fn fill(&self, extra: impl FnOnce(&HostDir) -> Result<(), Error>) -> Result<(), Error> {
        let dir = HostDir::new_on(&self.host, &self.path)?;
        LocalCell::make_with(&dir, self.described().description(), extra)
    }

    /// [`MakingDir::fill`], of an ephemeral cell, whose state `checkpoint` is, authenticated under
    /// `encrypting` ([`LocalCell::make_ephemeral`]).
    pub fn fill_ephemeral(
        &self,
        checkpoint: &crate::LocalCheckpoint,
        encrypting: impl bucket_cell::layout::KeyArg,
        extra: impl FnOnce(&HostDir) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let dir = HostDir::new_on(&self.host, &self.path)?;
        let description = self.described().description();
        LocalCell::make_ephemeral(&dir, description, checkpoint, encrypting, extra)
    }

    /// A hand-over brought all the files that the cell has in the directory ([`crate::handed_over`]),
    /// and `index` of what of it its bucket lacks, unless it is an ephemeral cell: its openings go by
    /// the index until the cell is open.
    pub fn brought(&self, index: Option<crate::CellIndex>) -> Result<(), Error> {
        let dir = HostDir::new_on(&self.host, &self.path)?;
        crate::layout::create_cell_dirs(&dir, self.described().cell.id)?;
        if let Some(index) = index {
            self.host.brought.set(&self.key, Arc::new(index));
        }
        Ok(())
    }

    /// Opens the cell for its maker ([`LocalCell::recover`]).
    pub fn recover(&self) -> Result<Recovering<HostDir>, Error> {
        LocalCell::recover(HostDir::new_on(&self.host, &self.path)?, self.described())
    }

    /// The cell is whole: openings find it from now on.
    pub fn made(self) {
        self.host.cell_dirs.change(&self.key, |dir| dir.stage = Stage::Made);
    }
}

impl Drop for MakingDir {
    fn drop(&mut self) {
        let given_up = self.host.cell_dirs.change(&self.key, |dir| match dir.stage {
            Stage::Making { owns } => {
                dir.stage = Stage::Removing { owes: owns };
                true
            }
            // Made, or removed since.
            Stage::Made | Stage::Removing { .. } => false,
        });
        if given_up == Some(true) {
            self.host.left(&self.key);
        }
    }
}

/// Makes the cell `described` at `path` on `host`, in a new directory, whole at once: one whose
/// bucket has all of it, as a cell at a version, or that a test makes.
pub fn create_host_on(host: &Arc<Host>, path: &Path, described: Described) -> Result<(), Error> {
    let making = MakingDir::begin(host, path, described)?;
    making.fill(|_| Ok(()))?;
    making.made();
    Ok(())
}

/// A directory claimed as an opening of the cell in it claims it ([`crate::Dir::claim`]): no cell is
/// open in it on its host until this is dropped.
struct Claimed<'a> {
    host: &'a Host,
    /// Let go after the claim is: a new directory that has its inode is never found claimed.
    pinned: PinnedDir,
}

impl<'a> Claimed<'a> {
    /// The directory at `path`, claimed: none if there is none, `WouldBlock` if a cell is open in
    /// it. Call it once no cell of it is closing ([`crate::closed_on`]), which it waits for holding
    /// its thread.
    fn at(host: &'a Host, path: &Path) -> io::Result<Option<Self>> {
        let Some(pinned) = crate::footprint::pin_dir(path)? else { return Ok(None) };
        host.dirs.claim_id(pinned.id())?;
        Ok(Some(Self { host, pinned }))
    }
}

impl Drop for Claimed<'_> {
    fn drop(&mut self) {
        self.host.dirs.unclaim_id(self.pinned.id());
    }
}

/// Deletes the cell at `path` on `host`, which no one has open, and returns what it was: `before`
/// ends it where else it is kept, as its bucket, held closed meanwhile; then it is gone, and its files
/// go. Those that fail to are left to be tried again ([`Host::removals`]), and said: they are no
/// cell's any more. Nothing is changed if `before` fails. [`NoCell`] if no cell is there, [`Unmade`]
/// if it is being made still, `WouldBlock` while it is open.
pub async fn delete_host_on(
    host: &Host,
    path: &Path,
    before: impl AsyncFnOnce(Described) -> Result<(), Error>,
) -> Result<Described, Error> {
    host.whole_cell_at(path)?;
    crate::closed_on(host, path).await.context("waiting for the cell's close")?;
    let claimed = crate::upload::blocking(|| Claimed::at(host, path));
    let claimed = claimed.context("taking the cell directory")?;
    // As it is now that no one else has it.
    let described = host.whole_cell_at(path)?;
    before(described.clone()).await?;
    host.begin_removal(path, None);
    drop(claimed);
    if let Err(err) = clear_dir_on(host, path).await {
        log::warn!("extent store: removing {}, to be tried again: {err}", path.display());
    }
    Ok(described)
}

/// Removes the directory at `path` on `host`, which is being removed ([`Stage::Removing`]), its
/// cell's head ended, with all it holds, and forgets what it was: nothing is done if it is gone
/// already, or is no cell directory. What fails to go is counted against its disk until it goes, at a
/// later call. `WouldBlock` while a cell is open in it, or another call removes it; `EBUSY` if a cell
/// is there, or its head is to end first.
pub async fn clear_dir_on(host: &Host, path: &Path) -> io::Result<()> {
    crate::closed_on(host, path).await?;
    host_fs::blocking_async(|| clear(host, path)).await
}

fn clear(host: &Host, path: &Path) -> io::Result<()> {
    let key = crate::by_dir::key(path);
    let Some(clearing) = host.cell_dirs.clearing(&key)? else { return Ok(()) };
    let Some(claimed) = Claimed::at(host, path)? else {
        clearing.gone();
        return Ok(());
    };
    fail::fail_point!("delete::cell", |_| Err(io::Error::other("failpoint delete::cell")));
    // sync host_fs: a whole directory's removal, on a thread of the blocking pool's.
    host_fs::remove_dir_all(path)?;
    // While its inode is pinned, so that neither is another directory's by then.
    crate::footprint::forget_pinned_id_on(host, claimed.pinned.id());
    clearing.gone();
    Ok(())
}
