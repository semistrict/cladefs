// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The VM side of ServeMemory and its F_DISK guest, shared by transient and soak.
//! Keep serving maps during commits and reclaim. A second attachment reads through
//! userfaultfd from the committed image, with none of the first attachment's private pages.

use super::stream::{Failure, RESPONSE, TOKEN, ask, bytes, guest_at_within};
use crate::client::CellClient;
use crate::memory_backend::{self, Limits, Listening};
use cladefs_core::Errno;
use cladefs_core::extent_requests::protocol as doc4;
use cladefs_core::test_data::noise;
use cladefs_wire::memory_backend::{Entry, FrameError, FromVmm, GuestRegion, ToVmm, recv, send};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use zerocopy::IntoBytes;

/// The VM's disks, each with a window of its own: [`Disk`]'s, and the one [`Disk::beside`] attaches.
const DEVICES: [&str; 2] = ["disk", "beside"];
const DISK: usize = 0;
const BESIDE: usize = 1;
const REPLY_TIMEOUT: Duration = Duration::from_secs(65);
/// Two copy chunks per commit, the first eligible for BlockDevice::stage.
pub(super) const SLOT: usize = 8 << 20;
pub(super) const SLOTS: usize = 8;
const SIZE: usize = SLOTS * SLOT;

/// The windows of a VM's disks, one after the other.
struct Window {
    base: usize,
    /// Of [`Disk`]'s, how many bytes the daemon has served lazily.
    lazy: AtomicUsize,
    /// How many times the daemon let go of the whole of [`Disk`]'s window (`Entry::None` over all of
    /// it), as a detach ends: the sign one has.
    released: AtomicUsize,
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: Last owner of the entire reservation, including all replacement VMAs.
        assert_eq!(unsafe { libc::munmap(self.base as *mut _, DEVICES.len() * SIZE) }, 0);
    }
}

fn checked(result: libc::c_int) {
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}

fn userfaultfd() -> File {
    // SAFETY: No pointer arguments. Only user-mode faults are needed for the test guest.
    let fd =
        unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | libc::O_NONBLOCK | 1) };
    assert!(fd >= 0, "userfaultfd: {}", std::io::Error::last_os_error());
    // SAFETY: The new descriptor has one owner.
    let file = unsafe { File::from_raw_fd(fd as i32) };
    // linux/userfaultfd.h: UFFDIO_API, EVENT_REMAP, WP_HUGETLBFS_SHMEM, WP_UNPOPULATED.
    let mut api = [0xaau64, (1 << 2) | (1 << 12) | (1 << 13), 0];
    // SAFETY: uffdio_api is three u64s, read and written during this call.
    checked(unsafe { libc::ioctl(file.as_raw_fd(), 0xc018aa3f_u64 as _, api.as_mut_ptr()) });
    file
}

impl Window {
    fn base_of(&self, disk: usize) -> usize {
        self.base + disk * SIZE
    }

    fn address(&self, disk: usize, slot: usize) -> *mut u8 {
        assert!(slot < SLOTS);
        (self.base_of(disk) + slot * SLOT) as *mut u8
    }

    fn write(&self, disk: usize, slot: usize, seed: u64) {
        let data = noise(seed, SLOT);
        // SAFETY: One guest writer, a whole slot within the attached window. No
        // references into it survive a remap. The backend synchronizes reclaim via WP.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.address(disk, slot), SLOT) };
    }

    fn read(&self, disk: usize, slot: usize) -> Vec<u8> {
        let mut data = vec![0; SLOT];
        // SAFETY: The guest owns this slot until detach and only reads it during this call.
        unsafe { std::ptr::copy_nonoverlapping(self.address(disk, slot), data.as_mut_ptr(), SLOT) };
        data
    }

    fn check(&self, disk: usize, slot: usize, seed: u64) {
        let data = self.read(disk, slot);
        let expected = noise(seed, SLOT);
        if data != expected {
            let at = data.iter().zip(&expected).position(|(a, b)| a != b).unwrap();
            let device = DEVICES[disk];
            panic!(
                "F_DISK {device} slot {slot} seed {seed}, byte {at}: {} != {}",
                data[at], expected[at]
            );
        }
    }

    fn apply(&self, uffd: &File, disk: usize, entry: Entry, files: &[File]) {
        // UFFDIO_REGISTER_MODE_MISSING | WP, with MINOR for shmem.
        let (offset, len, mode) = match entry {
            Entry::None { offset, len } | Entry::Zeros { offset, len } => (offset, len, 0),
            Entry::Lazy { offset, len } => (offset, len, 3),
            Entry::File { offset, len, .. } => (offset, len, 7),
        };
        let (fd, at, flags) = match entry {
            Entry::File { fd, file_offset, .. } => (files[fd].as_raw_fd(), file_offset, 0),
            _ => (-1, 0, libc::MAP_ANONYMOUS),
        };
        let (offset, len) = (offset as usize, len as usize);
        let ps = super::page_size() as usize;
        assert!(offset.is_multiple_of(ps) && len.is_multiple_of(ps) && len > 0);
        assert!(offset.checked_add(len).unwrap() <= SIZE);
        let dst = (self.base_of(disk) + offset) as *mut libc::c_void;
        let prot = if matches!(entry, Entry::None { .. }) {
            libc::PROT_NONE
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        };
        // SAFETY: Either a fresh mapping, or a page-aligned range of our reservation.
        let mapped = unsafe {
            libc::mmap(
                if mode == 0 { dst } else { std::ptr::null_mut() },
                len,
                prot,
                flags | libc::MAP_PRIVATE | if mode == 0 { libc::MAP_FIXED } else { 0 },
                fd,
                at as libc::off_t,
            )
        };
        assert_ne!(mapped, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
        if mode != 0 {
            // As in Firecracker, publish only registered VMAs. A concurrent load must
            // never see an unregistered zero page during a reclaim or a cold fault.
            let mut reg = [mapped as u64, len as u64, mode, 0];
            // SAFETY: uffdio_register is four u64s and names the live temporary mapping.
            checked(unsafe {
                libc::ioctl(uffd.as_raw_fd(), 0xc020aa00_u64 as _, reg.as_mut_ptr())
            });
            // SAFETY: The temporary mapping and the checked destination are disjoint and owned.
            let moved = unsafe {
                libc::mremap(mapped, len, len, libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED, dst)
            };
            assert_eq!(moved, dst, "{}", std::io::Error::last_os_error());
            if disk == DISK && matches!(entry, Entry::Lazy { .. }) {
                self.lazy.fetch_add(len, Ordering::Relaxed);
            }
        } else if disk == DISK && matches!(entry, Entry::None { .. }) && offset == 0 && len == SIZE
        {
            self.released.fetch_add(1, Ordering::Release);
        }
    }

    fn maps(&self, socket: UnixStream, ready: std::sync::mpsc::Sender<()>) {
        let uffd = userfaultfd();
        let regions = (DEVICES.iter().enumerate())
            .map(|(disk, device)| GuestRegion {
                base_host_virt_addr: self.base_of(disk) as u64,
                size: SIZE,
                offset: (disk * SIZE) as u64,
                page_size: super::page_size() as usize,
                pmem_id: Some((*device).into()),
                guest_phys_addr: None,
            })
            .collect();
        send(&socket, &FromVmm::Handshake { regions }, &[uffd.as_raw_fd()]).unwrap();
        loop {
            match recv::<ToVmm>(&socket) {
                Ok((ToVmm::Map { id, region: disk, entries }, files)) => {
                    assert!(disk < DEVICES.len(), "a map of region {disk}");
                    for entry in entries {
                        self.apply(&uffd, disk, entry, &files);
                    }
                    send(&socket, &FromVmm::Mapped { id }, &[]).unwrap();
                }
                Ok((ToVmm::Ready, _)) => ready.send(()).unwrap(),
                Err(FrameError::Gone) => break,
                other => panic!("unexpected memory backend message: {other:?}"),
            }
        }
    }
}

struct Attachment {
    guest: UnixStream,
    client: CellClient,
    served: JoinHandle<()>,
}

impl Attachment {
    fn open(path: &Path, disk: usize) -> Self {
        let (client, served) = super::connect(path, SIZE as u64);
        Self::stream(path, disk, client, served).unwrap()
    }

    /// Of a cell that may be closing still, its last commits refused by its disk with `trouble` until
    /// now: an opening is told so until it closed, and tried again, as a VM manager does.
    fn open_after(path: &Path, disk: usize, trouble: Errno) -> Self {
        loop {
            match super::try_connect(path, SIZE as u64) {
                Ok((client, served)) => return Self::stream(path, disk, client, served).unwrap(),
                Err(err) => assert_eq!(err.errno(), Some(trouble), "{err:#}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stream(
        path: &Path,
        disk: usize,
        client: CellClient,
        served: JoinHandle<()>,
    ) -> Result<Self, cladefs_core::Error> {
        let port = path.with_extension("vsock");
        let listener = UnixListener::bind(&port).unwrap();
        let device = Some(DEVICES[disk]);
        if let Err(err) =
            client.guest_stream(false, false, TOKEN, device, true, false, listener.as_fd())
        {
            std::fs::remove_file(port).unwrap();
            drop(client);
            served.join().unwrap();
            return Err(err.into());
        }
        let guest = guest_at_within(&port, REPLY_TIMEOUT).unwrap();
        std::fs::remove_file(port).unwrap();
        Ok(Self { guest, client, served })
    }

    fn ordered_slots(&mut self, slots: std::ops::Range<usize>) -> Result<(), Failure> {
        assert!(!slots.is_empty() && slots.end <= SLOTS);
        let run = doc4::DirtyRun {
            offset: ((slots.start * SLOT) as u64).to_le(),
            len: ((slots.len() * SLOT) as u64).to_le(),
        };
        self.commit(doc4::VIRTIO_EXTENT_COMMIT_DIRTY, run.as_bytes())
    }

    fn commit(&mut self, flags: u32, data: &[u8]) -> Result<(), Failure> {
        let request =
            bytes(doc4::VIRTIO_EXTENT_T_COMMIT, flags, Some(doc4::CommitArgs::default()), data);
        ask(&mut self.guest, &request, RESPONSE).map(drop)
    }

    fn close(self) {
        drop(self.guest);
        drop(self.client);
        self.served.join().unwrap();
    }
}

/// A VM that hung up its disk's cell, its memory still served.
pub(super) struct HungUp {
    path: PathBuf,
    window: Arc<Window>,
    socket: UnixStream,
    maps: JoinHandle<()>,
    backend: JoinHandle<Result<(), memory_backend::Error>>,
}

/// Why the cell at `path` can't be opened, if it can't: let go of again if it can.
pub(super) fn opening_fails(path: &Path) -> Option<Errno> {
    match super::try_connect(path, SIZE as u64) {
        Ok((client, served)) => {
            drop(client);
            served.join().unwrap();
            None
        }
        Err(err) => err.errno(),
    }
}

impl HungUp {
    /// Opens the cell again, the window's pages faulted back in from its committed image.
    pub fn attach(self) -> Disk {
        self.attach_as(|path| Attachment::open(path, DISK))
    }

    /// [`Self::attach`], the disk that refused the cell's last commits with `trouble` working again.
    pub fn attach_after(self, trouble: Errno) -> Disk {
        self.attach_as(|path| Attachment::open_after(path, DISK, trouble))
    }

    fn attach_as(self, open: impl FnOnce(&Path) -> Attachment) -> Disk {
        let Self { path, window, socket, maps, backend } = self;
        let before = window.lazy.load(Ordering::Relaxed);
        let attached = open(&path);
        let disk = Disk { path, window, socket, maps, backend, attached };
        assert!(disk.reclaimed() > before, "no populated image to fault back in");
        disk
    }
}

pub(super) struct Disk {
    pub path: PathBuf,
    window: Arc<Window>,
    socket: UnixStream,
    maps: JoinHandle<()>,
    backend: JoinHandle<Result<(), memory_backend::Error>>,
    attached: Attachment,
}

impl Disk {
    pub fn new(dir: &Path, private_bytes: u64) -> Self {
        Self::attaching(dir, dir.join("image"), private_bytes, |path| Attachment::open(path, DISK))
    }

    /// A VM of its own in `dir`, its disk the one at `path`, another's until its VM was killed as
    /// what it is on refused its last commits with `trouble`, and working again.
    pub fn of_a_killed_vm(dir: &Path, path: PathBuf, private_bytes: u64, trouble: Errno) -> Self {
        Self::attaching(dir, path, private_bytes, |path| {
            Attachment::open_after(path, DISK, trouble)
        })
    }

    fn attaching(
        dir: &Path,
        path: PathBuf,
        private_bytes: u64,
        open: impl FnOnce(&Path) -> Attachment,
    ) -> Self {
        let daemon = crate::Daemon::process();
        let tenant = super::default_tenant().unwrap();
        let memory = dir.join("memory");
        let cell = daemon.block_on(async {
            crate::cells::create(
                daemon,
                memory.clone(),
                16 << 20,
                cladefs_core::CellOf::New(0),
                (None, bucket_cell::cell::Kind::Memory, None, true),
            )
            .await
            .unwrap();
            crate::embedded::embed_at(daemon, &memory, tenant.memory_arena().clone()).await.unwrap()
        });
        let backend_socket = dir.join("memory.sock");
        let listener = UnixListener::bind(&backend_socket).unwrap();
        let limits = Limits {
            disk_private_bytes: private_bytes,
            disk_private_reclaim_on_pressure: false,
            ..Limits::default()
        };
        let backend = memory_backend::serve(
            Listening { listener, socket: backend_socket.clone() },
            tenant,
            cell,
            limits,
        );
        let socket = UnixStream::connect(backend_socket).unwrap();
        let window = Arc::new(Window {
            base: super::memory(DEVICES.len() * SIZE / super::page_size() as usize).as_ptr()
                as usize,
            lazy: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
        });
        let mapper = window.clone();
        let stream = socket.try_clone().unwrap();
        let (ready, wait) = std::sync::mpsc::channel();
        let maps = std::thread::spawn(move || mapper.maps(stream, ready));
        wait.recv_timeout(Duration::from_secs(10)).expect("ServeMemory handshake");
        let attached = open(&path);
        Self { path, window, socket, maps, backend, attached }
    }

    /// An Ordered reply can legitimately wait through the entire scripted outage.
    /// The cold attachment and all transient tests retain the usual deadline.
    pub fn allow_outage(&self, outage: Duration) {
        self.attached.guest.set_read_timeout(Some(REPLY_TIMEOUT + outage)).unwrap();
    }

    pub fn cell(&self) -> u64 {
        self.attached.client.cell()
    }

    pub fn reclaimed(&self) -> usize {
        self.window.lazy.load(Ordering::Relaxed)
    }

    /// Attaches the VM's other disk, the cell at `path`.
    pub fn beside(&self, path: PathBuf) -> Beside {
        let attached = Attachment::open(&path, BESIDE);
        Beside { path, window: Arc::clone(&self.window), attached }
    }

    pub fn write(&mut self, slot: usize, seed: u64) {
        self.window.write(DISK, slot, seed);
    }

    pub fn check(&self, slot: usize, seed: u64) {
        self.window.check(DISK, slot, seed);
    }

    /// Whether `slot` has what [`Self::write`] wrote there of `seed`.
    pub fn holds(&self, slot: usize, seed: u64) -> bool {
        self.window.read(DISK, slot) == noise(seed, SLOT)
    }

    pub fn ordered(&mut self, slot: usize) -> Result<(), Failure> {
        self.ordered_slots(slot..slot + 1)
    }

    pub fn ordered_slots(&mut self, slots: std::ops::Range<usize>) -> Result<(), Failure> {
        self.attached.ordered_slots(slots)
    }

    /// Writes `data` at `offset`.
    fn write_at(&mut self, offset: usize, data: &[u8]) {
        assert!(offset + data.len() <= SIZE);
        // SAFETY: As in [`Self::write`], within the window by the check above.
        unsafe {
            let to = (self.window.base_of(DISK) + offset) as *mut u8;
            std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
        }
    }

    fn read_at(&self, offset: usize, len: usize) -> Vec<u8> {
        assert!(offset + len <= SIZE);
        let mut data = vec![0; len];
        // SAFETY: As in [`Self::check`], within the window by the check above.
        unsafe {
            let from = (self.window.base_of(DISK) + offset) as *const u8;
            std::ptr::copy_nonoverlapping(from, data.as_mut_ptr(), len);
        }
        data
    }

    pub fn uploaded(&mut self) -> Result<(), Failure> {
        self.attached.commit(doc4::VIRTIO_EXTENT_COMMIT_UPLOADED, &[])
    }

    /// Detach drains queued snapshots without a full scan that could rewrite lost data.
    pub fn cold(self) -> Self {
        self.hang_up().attach()
    }

    /// Hangs up its cell, and returns once the daemon let go of it.
    pub fn hang_up(self) -> HungUp {
        let Self { path, window, socket, maps, backend, attached } = self;
        attached.close();
        HungUp { path, window, socket, maps, backend }
    }

    /// Reuse the same VM memory backend across a cold version open. The caller
    /// can interrupt bucket access after the writer has published and detached.
    pub fn into_version(mut self, outage: impl FnOnce() -> JoinHandle<()>) -> Self {
        let daemon = crate::Daemon::process();
        let cell = cladefs_core::CellId { tenant: 0, id: self.attached.client.cell() };
        let version = daemon.block_on(async {
            let version =
                crate::cells::make_version(daemon, self.path.clone(), None).await.unwrap();
            crate::cells::sync(daemon, self.path.clone()).await.unwrap();
            version
        });
        self.attached.close();
        let attempt = || {
            let (stream, server) = UnixStream::pair().unwrap();
            let served = std::thread::spawn(move || {
                crate::server::serve_connection(server, super::default_tenant().unwrap())
            });
            let opened = CellClient::over(
                stream,
                Path::new(&cell.to_string()),
                crate::client::Opening::DiskVersion(version),
            );
            match opened {
                Ok(client) => Attachment::stream(&self.path, DISK, client, served),
                Err(err) => {
                    served.join().unwrap();
                    Err(err)
                }
            }
        };
        let recovery = outage();
        let opened = attempt();
        recovery.join().unwrap();
        self.attached = opened.unwrap_or_else(|err| {
            eprintln!("version open during bucket outage failed: {err}");
            attempt().unwrap()
        });
        self
    }

    /// The whole VM goes at once, as if killed: its memory backend first, nothing detached.
    pub fn vanish(self) {
        self.socket.shutdown(std::net::Shutdown::Both).unwrap();
        self.maps.join().unwrap();
        self.attached.close();
        self.backend.join().unwrap().unwrap();
    }

    pub fn finish(self) {
        self.attached.close();
        self.socket.shutdown(std::net::Shutdown::Both).unwrap();
        self.maps.join().unwrap();
        self.backend.join().unwrap().unwrap();
    }
}

/// The other disk of a [`Disk`]'s VM.
pub(super) struct Beside {
    pub path: PathBuf,
    window: Arc<Window>,
    attached: Attachment,
}

impl Beside {
    pub fn write(&mut self, slot: usize, seed: u64) {
        self.window.write(BESIDE, slot, seed);
    }

    pub fn ordered(&mut self, slot: usize) -> Result<(), Failure> {
        self.attached.ordered_slots(slot..slot + 1)
    }

    pub fn check(&self, slot: usize, seed: u64) {
        self.window.check(BESIDE, slot, seed);
    }

    /// Hangs up its cell, as [`Disk::hang_up`].
    pub fn hang_up(self) {
        self.attached.close();
    }
}

/// Board 17613: a VM process that hangs up its disk's cell as it exits lets go of its window, which
/// is then its own: its VMM unmaps or reuses it, unordered with the daemon's detach, and what it
/// stored there but never committed is its own to lose. The detach judges none of it: nothing it
/// logs calls the window's pages untracked mutations or a failed verification, as the KASAN
/// nightly's "reading live DAX window: Bad address" did when a verify on detach raced an exiting
/// VMM. Its stores uncommitted make any verify of them at the detach say so, every time, with no
/// race to win.
#[test]
fn a_window_let_go_is_not_judged() {
    let log = crate::logging::capture();
    super::host();
    let dir = tempfile::tempdir().unwrap();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    disk.write(0, 1);
    disk.ordered(0).unwrap();
    // Stored, never committed: the guest's to lose as its VM goes.
    disk.write(1, 2);
    let released = disk.window.released.load(Ordering::Acquire);
    disk.attached.close();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while disk.window.released.load(Ordering::Acquire) == released {
        assert!(std::time::Instant::now() < deadline, "the daemon never detached the disk");
        std::thread::sleep(Duration::from_millis(10));
    }
    let judged: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.contains("UNTRACKED DAX MUTATION") || line.contains("DAX VERIFY ERROR"))
        .cloned()
        .collect();
    assert!(judged.is_empty(), "a window its VM let go of was judged: {judged:#?}");
    disk.socket.shutdown(std::net::Shutdown::Both).unwrap();
    disk.maps.join().unwrap();
    disk.backend.join().unwrap().unwrap();
}

/// Board 20034: a disk whose every commit writes some pages over and over and a few hardly ever,
/// so that each segment of its cell keeps some of the latter: the cell has its image relocate them,
/// as the guest writes on and reads through its window what is relocated under it. The bucket holds
/// about what is live, and the guest finds what it wrote, there and attached cold.
#[test]
fn a_disk_written_over_is_compacted_under_its_guest() {
    const PAGES: usize = 1024;
    const HOT_EVERY: usize = 16;
    const COMMITS: usize = 400;
    // The segments a checkpoint, and so a round, comes after.
    const ROUND: usize = 64;
    // Twice what is live, and four rounds' last commits, a few pages each. Not the segments of the
    // commits before, each with some pages live, 20 MiB and more.
    const MOST: usize = 2 * PAGES + 4 * ROUND * 3;
    super::host();
    let ps = super::page_size() as usize;
    assert!(PAGES * ps <= SIZE);
    let dir = tempfile::tempdir().unwrap();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    let mut seeds: Vec<u64> = (0..PAGES as u64).collect();
    let image =
        |seeds: &[u64]| -> Vec<u8> { seeds.iter().flat_map(|seed| noise(*seed, ps)).collect() };
    disk.write_at(0, &image(&seeds));
    let dirty = |pages: &[usize]| -> Vec<u8> {
        let run = |page: &usize| doc4::DirtyRun {
            offset: ((page * ps) as u64).to_le(),
            len: (ps as u64).to_le(),
        };
        pages.iter().flat_map(|page| run(page).as_bytes().to_vec()).collect()
    };
    let daemon = crate::Daemon::process();
    // Uploaded each, a segment of its own, by a sync of the cell: a commit that asks for it names no
    // pages, so it writes the whole image again, and leaves nothing to relocate. The daemon answers
    // it queued, which the sync leaves out (board 20313): so it waits until the cell has it.
    let open = daemon.table.instance(&crate::cells::cell_dir_key(&disk.path)).unwrap();
    let commit_uploaded = |disk: &mut Disk, pages: &[usize]| {
        let before = open.root().unwrap();
        disk.attached.commit(doc4::VIRTIO_EXTENT_COMMIT_DIRTY, &dirty(pages)).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while open.root().unwrap() == before {
            assert!(std::time::Instant::now() < until, "a commit never reached its cell");
            std::thread::sleep(Duration::from_micros(200));
        }
        daemon.block_on(crate::cells::sync(daemon, disk.path.clone())).unwrap();
    };
    let every: Vec<usize> = (0..PAGES).collect();
    for pages in every.chunks(64) {
        commit_uploaded(&mut disk, pages);
    }

    let relocated = local_cell::written().relocated;
    let mut cold = every.iter().copied().filter(|page| !page.is_multiple_of(HOT_EVERY)).cycle();
    for commit in 0..COMMITS {
        // Three of sixteen pages: more than the eighth under which the image itself would find the
        // extent sparse.
        let hot = (0..13).map(|nth| (commit * 13 + nth) % (PAGES / HOT_EVERY) * HOT_EVERY);
        let mut pages: Vec<usize> = hot.chain(cold.by_ref().take(3)).collect();
        pages.sort();
        for &page in &pages {
            seeds[page] = (PAGES * (commit + 1) + page) as u64;
            disk.write_at(page * ps, &noise(seeds[page], ps));
        }
        commit_uploaded(&mut disk, &pages);
        if commit % 50 == 49 {
            assert!(disk.read_at(0, PAGES * ps) == image(&seeds), "after commit {commit}");
        }
    }
    // Then a hot page a commit, so that what awaits a round is small whatever the segments are, a
    // round's at a time: what one empties, the next deletes. They run beside the commits, and on a
    // busy host behind them, so what each comes to is waited for.
    let cell = cladefs_core::CellId { tenant: 0, id: disk.cell() };
    let held = || {
        daemon.block_on(async {
            let bucket = crate::storage::daemon_bucket_on(daemon).unwrap();
            bucket_cell::collector::collect_cell(&*bucket, cell, 81).await.unwrap();
            let objects = bucket_cell::bucket::list(&*bucket, &cell.prefix()).await.unwrap();
            objects.iter().map(|object| object.size).sum::<u64>()
        })
    };
    let most = (MOST * ps) as u64;
    let mut commits = COMMITS..COMMITS + 12 * ROUND;
    loop {
        for commit in commits.by_ref().take(ROUND) {
            let page = commit % (PAGES / HOT_EVERY) * HOT_EVERY;
            seeds[page] = (PAGES * (commit + 1) + page) as u64;
            disk.write_at(page * ps, &noise(seeds[page], ps));
            commit_uploaded(&mut disk, &[page]);
        }
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while held() > most && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let held = held();
        if held <= most {
            break;
        }
        assert!(!commits.is_empty(), "{held} bytes held of a {} byte image", PAGES * ps);
    }
    assert!(local_cell::written().relocated > relocated, "nothing was relocated");

    drop(open);
    let disk = disk.cold();
    assert!(disk.read_at(0, PAGES * ps) == image(&seeds), "attached cold");
    disk.finish();
}

/// MEASURE ONLY: never committed.
#[test]
fn measure_compaction() {
    let small = std::env::var("WORK").unwrap() == "small";
    const PAGES: usize = 4096;
    const HOT_EVERY: usize = 16;
    const COMMITS: usize = 3000;
    super::host();
    let ps = super::page_size() as usize;
    let dir = tempfile::tempdir().unwrap();
    let mut disk = Disk::new(dir.path(), 256 << 20);
    let daemon = crate::Daemon::process();
    let open = daemon.table.instance(&crate::cells::cell_dir_key(&disk.path)).unwrap();
    let cell = cladefs_core::CellId { tenant: 0, id: disk.cell() };
    let bucket = crate::storage::daemon_bucket_on(daemon).unwrap();
    let held = || daemon.block_on(async {
        let objects = bucket_cell::bucket::list(&*bucket, &cell.prefix()).await.unwrap();
        objects.iter().map(|object| object.size).sum::<u64>()
    });
    let dirty = |pages: &[usize]| -> Vec<u8> {
        let run = |page: &usize| doc4::DirtyRun { offset: ((page * ps) as u64).to_le(), len: (ps as u64).to_le() };
        pages.iter().flat_map(|page| run(page).as_bytes().to_vec()).collect()
    };
    let (mut reply, mut landed, mut helds) = (Vec::new(), Vec::new(), Vec::new());
    let mut tag = 1u64;
    let mut commit = |disk: &mut Disk, pages: &[usize], note: bool, sync: bool| {
        for &page in pages { tag += 1; disk.write_at(page * ps, &noise(tag, ps)); }
        let before = open.root().unwrap();
        let t = std::time::Instant::now();
        disk.attached.commit(doc4::VIRTIO_EXTENT_COMMIT_DIRTY, &dirty(pages)).unwrap();
        if note { reply.push(t.elapsed().as_micros() as u64); }
        while open.root().unwrap() == before { std::thread::sleep(Duration::from_micros(20)); }
        if note { landed.push(t.elapsed().as_micros() as u64); }
        if sync { daemon.block_on(crate::cells::sync(daemon, disk.path.clone())).unwrap(); }
    };
    for pages in (0..PAGES).collect::<Vec<_>>().chunks(256) { commit(&mut disk, pages, false, true); }
    let first = local_cell::written();
    let mut cold = (0..PAGES).filter(|page| page % HOT_EVERY != 0).cycle();
    let mut hot = (0..PAGES).step_by(HOT_EVERY).cycle();
    for n in 0..COMMITS {
        // Small: a segment a commit, of 13 hot pages and 3 cold. Apart: a segment of four commits of
        // 32 pages, three hot, one cold.
        let (hots, colds) = match (small, n % 4) { (true, _) => (13, 3), (_, 3) => (0, 32), _ => (32, 0) };
        let mut pages: Vec<usize> = hot.by_ref().take(hots).chain(cold.by_ref().take(colds)).collect();
        pages.sort(); pages.dedup();
        commit(&mut disk, &pages, true, small || n % 4 == 3);
        if n % 100 == 99 { helds.push(held()); }
    }
    let last = local_cell::written();
    reply.sort(); landed.sort();
    let at = |v: &[u64], q: f64| v[((v.len() - 1) as f64 * q) as usize];
    let tail = &helds[helds.len() / 2..];
    eprintln!("MEASURE reply_us p50={} p99={} max={} landed_us p50={} p90={} p99={} max={} held_mib mean={:.1} max={:.1} last={:.1} relocated_mib={:.1} raw_mib={:.1} copied_mib={:.1} framed_mib={:.1}",
        at(&reply, 0.5), at(&reply, 0.99), at(&reply, 1.0), at(&landed, 0.5), at(&landed, 0.9), at(&landed, 0.99), at(&landed, 1.0),
        tail.iter().sum::<u64>() as f64 / tail.len() as f64 / 1048576.0, *tail.iter().max().unwrap() as f64 / 1048576.0, *tail.last().unwrap() as f64 / 1048576.0,
        (last.relocated - first.relocated) as f64 / 1048576.0, (last.raw - first.raw) as f64 / 1048576.0, (last.copied - first.copied) as f64 / 1048576.0, (last.framed - first.framed) as f64 / 1048576.0);
    drop(open);
    disk.finish();
}
