// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A database on a cell the host's extent daemon serves (TASK-300): its reads, and its window's
//! pages, are the daemon's cache's, the one copy of each extent every cell and VM it serves
//! shares; its writes and commits are the daemon's requests, as a VM's are.
//!
//! The window is a DAX window in this process's memory, as a VM process's is (doc-13): the daemon
//! maps its cache's pages there, read-only, and this process's faults there go to it, through
//! userfaultfd. So a page SQLite reads in place is the cache's page itself (or, on a host whose
//! pages are larger than 4 KiB such as 16 KiB arm64, a direct or composed host page in the
//! daemon's budgeted slabs).
//!
//! Or, embedded, a database on a cell of this process's own daemon ([`create_embedded`], board
//! 13909): the open cell itself, with no connection, window or thread of its own, as a process
//! holding many databases needs.
//!
//! Or a VFS's databases, the cells the daemon serves, each by its ID ([`Cells`], board 16879): what
//! a SQLite that loads this crate as an extension opens (`extension`).

use crate::vfs::{Databases, Name};
use crate::{Database, Options};
use anyhow::{Context as _, Error, ensure};
use block_device::{Contents, Run, Window};
use cladefs::{CellClient, CellId, DaemonDevice, Ending, MappingContents, WindowMapping};
use std::collections::HashMap;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, Weak};
use storage_device::{Device, DeviceHolder};

/// The database on the cell at `cell_dir` that the daemon listening at `socket` serves, made with
/// `capacity` bytes if it doesn't exist, its file mapped into a window of `window` bytes of this
/// process's address space, which takes memory only as the daemon maps its pages there: where the
/// host's pages fit the cell's blocks, unmapped elsewhere (see the module docs).
pub fn open(
    socket: &Path,
    cell_dir: &Path,
    capacity: u64,
    window: u64,
    options: Options,
) -> Result<Arc<Database>, Error> {
    // A SQLite cell, if the daemon makes it (TASK-364): one the FUSE mounts of its
    // cell leave be, as no filesystem's.
    let opened = cladefs::DaemonConnection::connect(socket)
        .and_then(|daemon| daemon.open_sqlite(cell_dir, capacity));
    let cell = opened.map_err(Error::new).with_context(|| {
        format!("opening {} on the daemon at {}", cell_dir.display(), socket.display())
    })?;
    over(Arc::new(cell), window, options)
}

/// The database on `cell`, a SQLite cell already open on the daemon (as a caller that made it by
/// ID, `libcladefs::Daemon::create_embedded`, has it), mapped as [`open`] maps it.
///
/// Refused on a host whose pages no window of the cell's blocks maps (`window_fits_host`): a
/// database there would read every page from the daemon over the socket, a copy of each in
/// SQLite's cache, rather than the daemon's cache's in place, which it once did, saying so only at
/// the info level (board 16879).
pub fn over(cell: Arc<CellClient>, window: u64, options: Options) -> Result<Arc<Database>, Error> {
    let block = u64::from(cladefs::Storage::BLOCK_SIZE);
    cladefs::pages::window_fits_host(block, cladefs::pages::page_size())
        .map_err(Error::new)
        .context(
            "a SQLite cell's database reads the daemon's pages in a window, which none maps",
        )?;
    // The window first, holding the cell alone: one whose making fails lets the cell go, then
    // its memory (`Drop`). The device after it, which a block device drops before its window,
    // opened or not (block_device's `Window`): so that a failed opening unmaps the window too,
    // which the device's hold on the cell kept mapped for the process's life (board 8551).
    let window = DaemonWindow::new(cell, window)?;
    let device = DeviceHolder::new(DaemonDevice::new(window.cell.clone().expect("a cell"))?);
    assert_eq!(device.block_size() as u64, block, "a daemon cell's blocks");
    Database::open_mapped(device, Box::new(window), options)
}

/// The database on the existing cell `cell` that the daemon listening at `socket` serves, mapped as
/// [`open`] maps it, into a window as large as the cell's capacity; and its connection's
/// [`Ending`].
fn open_cell(
    socket: &Path,
    cell: CellId,
    options: Options,
) -> Result<(Opened, Arc<Database>), Error> {
    let opened =
        cladefs::DaemonConnection::connect(socket).and_then(|daemon| daemon.open_cell(cell));
    let client = opened
        .map_err(Error::new)
        .with_context(|| format!("opening cell {cell} on the daemon at {}", socket.display()))?;
    let ending = client.ending();
    let window = client.capacity().next_multiple_of(cladefs::pages::page_size());
    let database = over(Arc::new(client), window, options)?;
    Ok((Opened { database: Arc::downgrade(&database), ending: Some(ending) }, database))
}

/// The databases on the cells the daemon serves, as one VFS serves them ([`Databases`], board
/// 16879): a main database's name is its cell's ID, `TENANT/CELL` in base 32, and its URI's `socket`
/// parameter the socket of the daemon its tenant's processes connect to (`file:TENANT/CELL?socket=
/// PATH`); its journals are named after it (`TENANT/CELL-journal`).
///
/// A cell is opened once in the process, however many connections open its database: the first
/// opens it, the others find it; and opened again once it lost its daemon (a restart), whatever
/// connections still hold it. The last to close it lets the cell go, as a VM process does as it
/// goes, waiting for the daemon to: its commits durable on the host, uploaded behind (SyncCell
/// waits for them in the bucket), and the cell free for a writer elsewhere.
pub struct Cells {
    options: Options,
    /// A slot for each cell something opens, has open or closes.
    cells: Mutex<HashMap<CellId, Arc<Slot>>>,
}

/// A cell's opening, which opening its database and closing it hold the slot through, one at a
/// time: so that a database is never closed under one opening it, nor opened twice.
#[derive(Default)]
struct Slot(Mutex<Opened>);

/// A cell's opening in the process: its database, while connections have it open, and its
/// connection's [`Ending`].
#[derive(Default)]
struct Opened {
    database: Weak<Database>,
    ending: Option<Ending>,
}

impl Opened {
    /// The database open, if its connection to the daemon has not ended: one whose connection
    /// ended while connections had it open lost its daemon, which went or was restarted, and
    /// fails what they ask from then on.
    fn live(&self) -> Option<Arc<Database>> {
        let ended = self.ending.as_ref().is_none_or(Ending::ended);
        self.database.upgrade().filter(|_| !ended)
    }
}

impl Cells {
    /// The cells' databases, opened with `options`.
    pub fn new(options: Options) -> Self {
        Self { options, cells: Mutex::default() }
    }

    /// `cell`'s slot, made if it has none.
    fn slot(&self, cell: CellId) -> Arc<Slot> {
        self.cells.lock().unwrap().entry(cell).or_default().clone()
    }

    /// Forgets `cell`'s slot, `slot`, if nothing else holds it and its database is gone: both who
    /// open a cell and who close it take its slot from the map, under its lock, so that none does
    /// meanwhile.
    fn forget(&self, cell: CellId, slot: Arc<Slot>) {
        let mut cells = self.cells.lock().unwrap();
        if Arc::strong_count(&slot) == 2 && slot.0.lock().unwrap().database.strong_count() == 0 {
            cells.remove(&cell);
        }
    }

    /// The database on `cell`, under `slot`, opened once more as `name`: opening the cell if
    /// nothing has it open, or what has it lost its daemon. The connections holding a database
    /// that lost its daemon fail at their next lock, before any journal of theirs is opened, so
    /// that none reaches the journals of the new opening, which go by the same names.
    fn open_in(&self, slot: &Slot, cell: CellId, name: &Name<'_>) -> Result<Arc<Database>, Error> {
        let mut opened = slot.0.lock().unwrap();
        let database = match opened.live() {
            Some(database) => database,
            None => {
                let socket = name.parameter("socket").with_context(|| {
                    format!("opening cell {cell}: its URI names no daemon socket (`?socket=PATH`)")
                })?;
                let (opening, database) = open_cell(Path::new(&socket), cell, self.options)?;
                *opened = opening;
                database
            }
        };
        database.open_database(name.as_str())?;
        Ok(database)
    }
}

/// The cell a database's file, or one of its journals, is named after: `TENANT/CELL`, then, a
/// journal's, a `-` and what SQLite adds (`-journal`), as base 32 has no `-`.
fn cell_of(name: &str) -> Result<CellId, Error> {
    let cell = name.split_once('-').map_or(name, |(cell, _)| cell);
    cell.parse().map_err(Error::msg)
}

impl Databases for Cells {
    fn open(&self, name: &Name<'_>) -> Result<Arc<Database>, Error> {
        // The whole name a cell's, a journal's refused as a main database.
        let cell: CellId = name.as_str().parse().map_err(Error::msg)?;
        let slot = self.slot(cell);
        let opened = self.open_in(&slot, cell, name);
        self.forget(cell, slot);
        opened
    }

    fn close(&self, database: Arc<Database>) -> Result<(), Error> {
        let name = database.name().expect("a database opened has its name");
        let cell = cell_of(&name).expect("a database opened by a cell's name");
        let slot = self.slot(cell);
        {
            let mut opened = slot.0.lock().unwrap();
            database.close_database();
            // The slot's opening, or one that lost its daemon, which a new opening replaced.
            let current = opened.database.ptr_eq(&Arc::downgrade(&database));
            if database.opens() == 0 && current {
                // The last: its window and cell go with it, under the slot; and the daemon closes
                // the connection, which it marked going, so that the next to open the cell waits
                // for it to let the cell go, rather than being refused (`EBUSY`).
                let ending = std::mem::take(&mut *opened).ending;
                drop(database);
                if let Some(ending) = ending {
                    ending.wait();
                }
            }
        }
        self.forget(cell, slot);
        Ok(())
    }

    fn find(&self, name: &str) -> Option<Arc<Database>> {
        // A name no cell's is no database's.
        let cell = cell_of(name).ok()?;
        let slot = self.cells.lock().unwrap().get(&cell)?.clone();
        slot.0.lock().unwrap().database.upgrade()
    }
}

/// cladefs: a database on a new SQLite cell of `tenant`'s, of `capacity` bytes, on a disk of this
/// process's own daemon, open in its process with no VM-process wire (`cladefsd::embedded`, board
/// 13909): no socket, window or thread of its own, its reads the open cell's. The cell's ID, and
/// the database, which holds the cell open until it is closed and dropped.
pub fn create_embedded(
    daemon: &Arc<cladefs::cladefsd::Daemon>,
    tenant: u64,
    capacity: u64,
    options: Options,
) -> Result<(cladefs::CellId, Arc<Database>), Error> {
    use cladefs::cladefsd::embedded::Kind;
    let made = futures::executor::block_on(daemon.create_embedded(tenant, capacity, Kind::Sqlite));
    let cell = made.map_err(Error::new).context("making an embedded SQLite cell")?;
    let id = cell.id();
    Ok((id, over_embedded(cell, options)?))
}

/// cladefs: the database on the existing SQLite cell `cell`, kept on a disk of this process's own
/// daemon, open in its process as [`create_embedded`]'s is.
pub fn open_embedded(
    daemon: &Arc<cladefs::cladefsd::Daemon>,
    cell: cladefs::CellId,
    options: Options,
) -> Result<Arc<Database>, Error> {
    let opened = futures::executor::block_on(daemon.open_embedded(cell));
    let opened = opened.map_err(Error::new).with_context(|| format!("opening cell {cell}"))?;
    over_embedded(opened, options)
}

/// The database on `cell`'s device, which holds the cell from then on.
fn over_embedded(
    cell: Arc<cladefs::cladefsd::embedded::EmbeddedCell>,
    options: Options,
) -> Result<Arc<Database>, Error> {
    let device = cell.device()?;
    drop(cell);
    Database::open(DeviceHolder::new(device), options)
}

/// A cell's DAX window in this process's memory. See the module docs.
pub struct DaemonWindow {
    /// The cell, which goes before the memory does.
    cell: Option<Arc<CellClient>>,
    memory: NonNull<u8>,
    size: u64,
}

// SAFETY: the memory is the daemon's to change, through the cell, whose requests may come from
// any thread; this process only reads it.
unsafe impl Send for DaemonWindow {}
// SAFETY: as Send's: shared, this process only reads the memory, which the daemon changes.
unsafe impl Sync for DaemonWindow {}

impl DaemonWindow {
    /// `cell`'s window, in `size` bytes of new address space.
    pub fn new(cell: Arc<CellClient>, size: u64) -> Result<Self, Error> {
        // SAFETY: new anonymous memory, which the window takes over.
        let memory = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        ensure!(
            memory != libc::MAP_FAILED,
            "mapping {size} bytes for the window: {}",
            std::io::Error::last_os_error()
        );
        let memory = NonNull::new(memory.cast::<u8>()).expect("a mapping");
        let window = Self { cell: Some(cell), memory, size };
        // A writer's window copies on write, of one private page at least; this process never
        // writes it, so that none is ever made. In-process SQLite windows opt out of parking
        // unresolved daemon-loss faults so loss fails promptly even when an embedder registers an
        // `on_lost` notification callback (board 2610, review 483 #3047).
        // SAFETY: the memory is this window's alone, and outlives the cell (`Drop`).
        unsafe { window.cell().create_in_process_dax_window_in_host_memory(memory, size, None, 1) }
            .map_err(Error::new)
            .context("creating the window")?;
        Ok(window)
    }

    fn cell(&self) -> &CellClient {
        self.cell.as_ref().expect("a cell until dropped")
    }
}

impl Window for DaemonWindow {
    fn memory(&self) -> (NonNull<u8>, u64) {
        (self.memory, self.size)
    }

    fn map(&self, _device: &dyn Device, runs: &[Run]) -> Result<(), Error> {
        let mappings: Vec<_> = (runs.iter())
            .map(|run| WindowMapping {
                window_offset: run.at,
                len: run.len,
                contents: match run.contents {
                    Contents::Extent { extent, offset } => {
                        MappingContents::Extent { extent, offset }
                    }
                    Contents::Zeros => MappingContents::Zeros,
                },
            })
            .collect();
        self.cell().map_many(&mappings).map_err(Error::new).context("mapping the window")
    }

    fn unmap(&self, at: u64, len: u64) -> Result<(), Error> {
        self.cell().unmap(at, len).map_err(Error::new).context("unmapping the window")
    }

    fn is_lost(&self) -> bool {
        self.cell().daemon_lost()
    }
}

impl Drop for DaemonWindow {
    fn drop(&mut self) {
        // The memory goes once the cell, whose fault thread serves it, has: unless something
        // holds the cell still, when the memory stays, as the cell may yet map it. Nothing does
        // where its holders go before it, as `open`'s do, and a block device's.
        match Arc::try_unwrap(self.cell.take().expect("a cell")) {
            Ok(cell) => drop(cell),
            // Held still: a bug of its holders'; its memory stays mapped for the cell.
            Err(_) => {
                log::error!("sqlite_cladefs: a window's cell outlives it: its memory stays mapped");
                return;
            }
        }
        // SAFETY: the window's memory, which nothing uses with the cell gone.
        unsafe { libc::munmap(self.memory.as_ptr().cast(), self.size as usize) };
    }
}
