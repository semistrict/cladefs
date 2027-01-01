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
/// The region of a VM's guest memory, of one that has any ([`How::queue`]), after its disks' windows.
const RAM: usize = DEVICES.len();
const RAM_BYTES: usize = 1 << 20;
/// Where its guest finds it.
const RAM_GPA: u64 = 1 << 30;

/// A VM's disks' windows, and its guest memory.
const RESERVED: usize = DEVICES.len() * SIZE + RAM_BYTES;

/// The windows of a VM's disks, one after the other.
struct Window {
    base: usize,
    /// Of [`Disk`]'s, how many bytes the daemon has served lazily.
    lazy: AtomicUsize,
    /// How many times the daemon let go of the whole of [`Disk`]'s window (`Entry::None` over all of
    /// it), as a detach ends: the sign one has.
    released: AtomicUsize,
    /// Whether the VM has guest memory, its region [`RAM`].
    ram: bool,
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: Last owner of the entire reservation, including all replacement VMAs.
        assert_eq!(unsafe { libc::munmap(self.base as *mut _, RESERVED) }, 0);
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

    /// The guest writes the first page of `slot`, as a database does its log's.
    fn write_page(&self, disk: usize, slot: usize, seed: u64) {
        let data = page_of(seed);
        // SAFETY: As in `write`: a page of the slot.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.address(disk, slot), data.len())
        };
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

    fn maps(
        &self,
        socket: UnixStream,
        ready: std::sync::mpsc::Sender<()>,
        replies: std::sync::mpsc::Sender<ToVmm>,
    ) {
        let uffd = userfaultfd();
        let ram = self.ram.then(|| GuestRegion {
            base_host_virt_addr: self.base_of(RAM) as u64,
            size: RAM_BYTES,
            offset: 0,
            page_size: super::page_size() as usize,
            pmem_id: None,
            guest_phys_addr: Some(RAM_GPA),
        });
        let regions = (DEVICES.iter().enumerate())
            .map(|(disk, device)| GuestRegion {
                base_host_virt_addr: self.base_of(disk) as u64,
                size: SIZE,
                offset: (disk * SIZE) as u64,
                page_size: super::page_size() as usize,
                pmem_id: Some((*device).into()),
                guest_phys_addr: None,
            })
            .chain(ram)
            .collect();
        send(&socket, &FromVmm::Handshake { regions }, &[uffd.as_raw_fd()]).unwrap();
        loop {
            match recv::<ToVmm>(&socket) {
                Ok((ToVmm::Map { id, region: disk, entries }, files)) => {
                    assert!(disk < DEVICES.len() + usize::from(self.ram), "a map of region {disk}");
                    for entry in entries {
                        self.apply(&uffd, disk, entry, &files);
                    }
                    send(&socket, &FromVmm::Mapped { id }, &[]).unwrap();
                }
                Ok((ToVmm::Ready, _)) => ready.send(()).unwrap(),
                // Unheard by a test that stopped waiting for it.
                Ok((
                    reply @ (ToVmm::CommitQueueAttached { .. }
                    | ToVmm::CommitQueueRefused { .. }
                    | ToVmm::CommitQueueState { .. }),
                    _,
                )) => drop(replies.send(reply)),
                Err(FrameError::Gone) => break,
                other => panic!("unexpected memory backend message: {other:?}"),
            }
        }
    }
}

/// A page a guest writes, of `seed`.
pub(super) fn page_of(seed: u64) -> Vec<u8> {
    noise(seed, super::page_size() as usize)
}

/// The dirty run of a commit of the first page of `slot`.
fn page_run(slot: usize) -> doc4::DirtyRun {
    assert!(slot < SLOTS);
    doc4::DirtyRun { offset: ((slot * SLOT) as u64).to_le(), len: super::page_size().to_le() }
}

struct Attachment {
    guest: UnixStream,
    client: CellClient,
    served: JoinHandle<()>,
}

impl Attachment {
    fn open(path: &Path, disk: usize) -> Self {
        Self::open_sized(path, disk, SLOTS)
    }

    /// Of a disk of `slots`, if it is new, which its window has more room than.
    fn open_sized(path: &Path, disk: usize, slots: usize) -> Self {
        let (client, served) = super::connect(path, (slots * SLOT) as u64);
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
    replies: std::sync::mpsc::Receiver<ToVmm>,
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
        let Self { path, window, socket, replies, maps, backend } = self;
        let before = window.lazy.load(Ordering::Relaxed);
        let attached = open(&path);
        let disk = Disk { path, window, socket, replies, maps, backend, attached };
        assert!(disk.reclaimed() > before, "no populated image to fault back in");
        disk
    }
}

pub(super) struct Disk {
    pub path: PathBuf,
    window: Arc<Window>,
    socket: UnixStream,
    replies: std::sync::mpsc::Receiver<ToVmm>,
    maps: JoinHandle<()>,
    backend: JoinHandle<Result<(), memory_backend::Error>>,
    attached: Attachment,
}

/// How a [`Disk`] is, other than [`Disk::new`]'s.
#[derive(Clone, Copy, Debug)]
pub(super) struct How {
    /// What its cell's commits wait for.
    pub fsync: bucket_cell::layout::Fsync,
    /// Its size, of its window's [`SLOTS`].
    pub slots: usize,
    /// Whether its VM has guest memory, where its commit virtqueue is ([`Disk::queue`]).
    pub queue: bool,
}

impl Default for How {
    fn default() -> Self {
        Self { fsync: bucket_cell::layout::Fsync::Ordered, slots: SLOTS, queue: false }
    }
}

impl Disk {
    pub fn new(dir: &Path, private_bytes: u64) -> Self {
        Self::new_as(dir, private_bytes, How::default())
    }

    pub fn new_as(dir: &Path, private_bytes: u64, how: How) -> Self {
        let How { fsync, slots, queue } = how;
        Self::attaching(dir, dir.join("image"), private_bytes, queue, |path| {
            if fsync == bucket_cell::layout::Fsync::Wal {
                // Made by the control plane (`CreateCell`), which says its level.
                let daemon = crate::Daemon::process();
                let made = crate::cells::create_with_wal(
                    daemon,
                    path.to_owned(),
                    (slots * SLOT) as u64,
                    cladefs_core::CellOf::New(0),
                    (None, bucket_cell::cell::Kind::Disk, None, false),
                    fsync,
                    false,
                );
                daemon.block_on(made).unwrap();
            }
            Attachment::open_sized(path, DISK, slots)
        })
    }

    /// A VM of its own in `dir`, its disk the one at `path`, another's until its VM was killed as
    /// what it is on refused its last commits with `trouble`, and working again.
    pub fn of_a_killed_vm(dir: &Path, path: PathBuf, private_bytes: u64, trouble: Errno) -> Self {
        Self::attaching(dir, path, private_bytes, false, |path| {
            Attachment::open_after(path, DISK, trouble)
        })
    }

    fn attaching(
        dir: &Path,
        path: PathBuf,
        private_bytes: u64,
        ram: bool,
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
            base: super::memory(RESERVED / super::page_size() as usize).as_ptr() as usize,
            lazy: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            ram,
        });
        let mapper = window.clone();
        let stream = socket.try_clone().unwrap();
        let (ready, wait) = std::sync::mpsc::channel();
        let (replied, replies) = std::sync::mpsc::channel();
        let maps = std::thread::spawn(move || mapper.maps(stream, ready, replied));
        wait.recv_timeout(Duration::from_secs(10)).expect("ServeMemory handshake");
        let attached = open(&path);
        Self { path, window, socket, replies, maps, backend, attached }
    }

    /// An Ordered reply can legitimately wait through the entire scripted outage.
    /// The cold attachment and all transient tests retain the usual deadline.
    pub fn allow_outage(&self, outage: Duration) {
        self.attached.guest.set_read_timeout(Some(REPLY_TIMEOUT + outage)).unwrap();
    }

    pub fn cell(&self) -> u64 {
        self.attached.client.cell()
    }

    /// Its VM process frees `extent` of its cell itself, committing nothing.
    pub fn free(&self, extent: cladefs_core::ExtentId) -> Result<(), Errno> {
        self.attached.client.free(extent)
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

    pub fn uploaded(&mut self) -> Result<(), Failure> {
        self.attached.commit(doc4::VIRTIO_EXTENT_COMMIT_UPLOADED, &[])
    }

    /// The guest writes the first page of `slot`, which [`Self::ordered_page`] commits: its `fsync`.
    pub fn write_page(&mut self, slot: usize, seed: u64) {
        self.window.write_page(DISK, slot, seed);
    }

    pub fn ordered_page(&mut self, slot: usize) -> Result<(), Failure> {
        self.attached.commit(doc4::VIRTIO_EXTENT_COMMIT_DIRTY, page_run(slot).as_bytes())
    }

    /// Whether its VM's connection to its memory backend is gone, which ends the VM.
    pub fn vm_ended(&self) -> bool {
        self.maps.is_finished() || self.backend.is_finished()
    }

    /// What its VM's memory backend ended with.
    pub fn ended_with(self) -> Result<(), String> {
        let Self { socket, maps, backend, attached, .. } = self;
        attached.close();
        // Shut already, if the backend ended first.
        let _ = socket.shutdown(std::net::Shutdown::Both);
        maps.join().unwrap();
        backend.join().unwrap().map_err(|err| err.to_string())
    }

    /// Attaches its guest's commit virtqueue, as its VMM does once its driver has set it up.
    pub fn queue(&self) -> CommitQueue {
        let eventfd = || {
            // SAFETY: Makes an eventfd, owned below.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            // SAFETY: Just made, owned here.
            unsafe { File::from_raw_fd(fd) }
        };
        let queue = CommitQueue {
            window: Arc::clone(&self.window),
            kick: eventfd(),
            call: eventfd(),
            sent: 0,
        };
        let attach = FromVmm::AttachCommitQueue {
            id: 1,
            device: DEVICES[DISK].into(),
            size: doc4::VIRTIO_EXTENT_COMMIT_VQ_SIZE,
            desc_table: RAM_GPA + CommitQueue::DESCRIPTORS as u64,
            avail_ring: RAM_GPA + CommitQueue::AVAILABLE as u64,
            used_ring: RAM_GPA + CommitQueue::USED as u64,
            next_avail: 0,
            next_used: 0,
        };
        send(&self.socket, &attach, &[queue.kick.as_raw_fd(), queue.call.as_raw_fd()]).unwrap();
        let attached = self.replies.recv_timeout(REPLY_TIMEOUT).unwrap();
        assert_eq!(attached, ToVmm::CommitQueueAttached { id: 1 });
        queue
    }

    /// Detach drains queued snapshots without a full scan that could rewrite lost data.
    pub fn cold(self) -> Self {
        self.hang_up().attach()
    }

    /// Hangs up its cell, and returns once the daemon let go of it.
    pub fn hang_up(self) -> HungUp {
        let Self { path, window, socket, replies, maps, backend, attached } = self;
        attached.close();
        HungUp { path, window, socket, replies, maps, backend }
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

/// The guest's end of its disk's commit virtqueue (`F_COMMIT_VQ`), a split ring in its memory: what
/// its driver's `fsync` goes by, and not by the stream [`Disk::ordered`] asks on.
pub(super) struct CommitQueue {
    window: Arc<Window>,
    kick: File,
    /// What the daemon interrupts the guest by, which polls here. Held open for it.
    call: File,
    sent: u16,
}

impl CommitQueue {
    const DESCRIPTORS: usize = 0;
    const AVAILABLE: usize = 0x1000;
    const USED: usize = 0x2000;
    const REQUESTS: usize = 0x3000;
    /// A request's bytes, its response's after them.
    const REQUEST: usize = 64;
    const RESPONSE: usize = 32;
    const UNANSWERED: u32 = u32::MAX;

    fn at<T>(&self, offset: usize) -> *mut T {
        assert!(offset + size_of::<T>() <= RAM_BYTES);
        (self.window.base_of(RAM) + offset) as *mut T
    }

    fn put<T>(&self, offset: usize, value: T) {
        // SAFETY: In the guest's memory, mapped as long as its window, aligned by its callers. The
        // daemon reads and writes it by system calls alone.
        unsafe { self.at::<T>(offset).write_volatile(value) };
    }

    fn get<T: Copy>(&self, offset: usize) -> T {
        // SAFETY: As in `put`.
        unsafe { self.at::<T>(offset).read_volatile() }
    }

    fn request(sent: u16) -> usize {
        Self::REQUESTS + usize::from(sent) * Self::REQUEST
    }

    /// Commits the first page of `slot`, returning which commit it is, for [`Self::answer`].
    pub fn commit_page(&mut self, slot: usize) -> u16 {
        const NEXT: u16 = 1;
        const WRITE: u16 = 2;
        let sent = self.sent;
        let (head, at) = (sent * 2, Self::request(sent));
        assert!(head + 1 < doc4::VIRTIO_EXTENT_COMMIT_VQ_SIZE, "more commits than descriptors");
        let request = doc4::VqCommitReq {
            flags: doc4::VIRTIO_EXTENT_COMMIT_DIRTY.to_le(),
            nr_runs: 1u32.to_le(),
        };
        self.put(at, request);
        self.put(at + size_of_val(&request), page_run(slot));
        self.put(at + Self::RESPONSE, Self::UNANSWERED);
        let readable = size_of_val(&request) + size_of::<doc4::DirtyRun>();
        let describe = |index: u16, at: usize, len: usize, flags: u16, next: u16| {
            let descriptor = Self::DESCRIPTORS + usize::from(index) * 16;
            self.put(descriptor, RAM_GPA + at as u64);
            self.put(descriptor + 8, len as u32);
            self.put(descriptor + 12, flags);
            self.put(descriptor + 14, next);
        };
        describe(head, at, readable, NEXT, head + 1);
        describe(head + 1, at + Self::RESPONSE, size_of::<u32>(), WRITE, 0);
        self.put(Self::AVAILABLE + 4 + usize::from(sent) * 2, head);
        std::sync::atomic::fence(Ordering::SeqCst);
        self.sent += 1;
        self.put(Self::AVAILABLE + 2, self.sent);
        std::io::Write::write_all(&mut &self.kick, &1u64.to_ne_bytes()).unwrap();
        sent
    }

    /// What the daemon answered commit `sent`, if it did.
    pub fn answer(&self, sent: u16) -> Option<Result<(), Errno>> {
        let used: u16 = self.get(Self::USED + 2);
        std::sync::atomic::fence(Ordering::SeqCst);
        (used > sent).then(|| match self.get(Self::request(sent) + Self::RESPONSE) {
            0 => Ok(()),
            Self::UNANSWERED => panic!("commit {sent} used, and not answered"),
            status => Err(Errno::from_raw(status.cast_signed())),
        })
    }

    /// [`Self::answer`], once there is one within `timeout`.
    pub fn answered(&self, sent: u16, timeout: Duration) -> Option<Result<(), Errno>> {
        let mut answer = None;
        super::eventually(timeout, super::Poll::Sleep(1), || {
            answer = self.answer(sent);
            answer.is_some()
        });
        // Its interrupt, by which a guest would hear of it, is not waited for.
        let _ = &self.call;
        answer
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
