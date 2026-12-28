// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The disk an unkernel guest serves: an ext4 on a block device of the guest's, which the guest
//! program mounts itself. It is the guest's first process, with no initramfs to have mounted
//! anything before it.
//!
//! A disk made before 2026-12-26 may hold an XFS instead, which is mounted too, though nothing tests
//! it (`dead-ends/xfs-reflink-disks.md`), and keeps the size it has.

#![cfg(target_os = "linux")]

use std::ffi::{CString, c_char, c_ulong};
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How a [`GuestDisk`] is mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Files' data is read and written in the device itself, a window on the host's memory, and
    /// never in the guest's page cache. A device that can't fails the mount.
    pub dax: bool,
    /// The blocks files free are discarded as the journal commits.
    pub discard: bool,
    /// Nothing is written, the journal's replay included.
    pub read_only: bool,
}

impl Options {
    /// `filesystem`'s own options.
    fn data(self, filesystem: Filesystem) -> String {
        // Said either way, as an image may ask for it.
        let mut data = String::from(if self.discard { "discard" } else { "nodiscard" });
        if filesystem == Filesystem::Ext4 {
            // An image says what ext4 does on finding it corrupt, and may ask for a panic: a
            // tenant's image doesn't choose that. XFS shuts down, whatever the image.
            data.push_str(",errors=remount-ro");
        }
        if self.dax {
            data.push_str(",dax=always");
        }
        if self.read_only {
            data.push_str(",norecovery");
        }
        data
    }

    fn flags(self) -> c_ulong {
        let read_only = if self.read_only { libc::MS_RDONLY } else { 0 };
        libc::MS_NOATIME | libc::MS_NODEV | libc::MS_NOSUID | read_only
    }
}

/// What a disk holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filesystem {
    Ext4,
    /// As cladefs's disks were until 2026-12-26.
    Xfs,
}

impl Filesystem {
    /// What `dev` holds: an ext4, unless it starts as an XFS does. The mount refuses anything else.
    fn of(dev: &Path) -> io::Result<Self> {
        let mut magic = [0; 4];
        File::open(dev)?.read_exact(&mut magic)?;
        Ok(if magic == *b"XFSB" { Self::Xfs } else { Self::Ext4 })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ext4 => "ext4",
            Self::Xfs => "xfs",
        }
    }
}

/// A filesystem the guest mounted, until [`Self::unmount`].
#[derive(Debug)]
pub struct GuestDisk {
    dev: PathBuf,
    root: PathBuf,
    filesystem: Filesystem,
}

impl GuestDisk {
    /// Mounts the filesystem of `dev` at `root`, which it makes. [`prepare`] comes first: it is what
    /// makes `dev`.
    pub fn mount(dev: &Path, root: &Path, options: Options) -> io::Result<Self> {
        let filesystem = Filesystem::of(dev)?;
        mount(dev, root, filesystem.name(), options.flags(), &options.data(filesystem))?;
        Ok(Self { dev: dev.to_owned(), root: root.to_owned(), filesystem })
    }

    /// Grows an ext4 to fill its device, if it doesn't yet. An XFS keeps the size it has.
    pub fn grow(&self) -> io::Result<()> {
        if self.filesystem == Filesystem::Xfs {
            eprintln!("{} is an XFS, left the size it is", self.dev.display());
            return Ok(());
        }
        // Linux's ioctl numbers, the same on every architecture of ours.
        const BLKGETSIZE64: u32 = 0x8008_1272; // _IOR(0x12, 114, size_t)
        const EXT4_IOC_RESIZE_FS: u32 = 0x4008_6610; // _IOW('f', 16, __u64)

        let dev = File::open(&self.dev)?;
        let mut bytes: u64 = 0;
        // SAFETY: `dev` is open, and the ioctl writes a u64 through the pointer.
        if unsafe { libc::ioctl(dev.as_raw_fd(), BLKGETSIZE64 as _, &mut bytes) } != 0 {
            return Err(io::Error::last_os_error());
        }

        let root = File::open(&self.root)?;
        // SAFETY: a `statfs` is integers, for which zeroes are valid.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `root` is open, and the call writes a `statfs` through the pointer.
        if unsafe { libc::fstatfs(root.as_raw_fd(), &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The mount refused an ext4 larger than its device, so this many blocks never shrink it.
        // ext4 does nothing for the size it has, and leaves out a last group too short to use.
        let blocks = u64::try_from(stat.f_bsize)
            .ok()
            .and_then(|block| bytes.checked_div(block))
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: `root` is open, and the ioctl reads a u64 through the pointer.
        if unsafe { libc::ioctl(root.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &blocks) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Unmounts it, with all it holds written to its device. Its last users, of connections just
    /// closed, are given two seconds to let go of it.
    pub fn unmount(self) -> io::Result<()> {
        const ATTEMPTS: usize = 40;
        const PAUSE: Duration = Duration::from_millis(50);

        let root = path(&self.root)?;
        // SAFETY: `sync` takes nothing.
        unsafe { libc::sync() };
        let mut attempt = 1;
        loop {
            // SAFETY: `root` is a NUL-terminated string that outlives the call.
            if unsafe { libc::umount2(root.as_ptr(), 0) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EBUSY) || attempt == ATTEMPTS {
                return Err(err);
            }
            attempt += 1;
            std::thread::sleep(PAUSE);
        }
    }
}

/// Makes what the guest's first process needs before anything else: `/dev`, with its disks, its
/// standard streams on the console, and `/proc`, through which the servers reopen a file they
/// hold.
pub fn prepare() -> io::Result<()> {
    mount_pseudo("devtmpfs", Path::new("/dev"), 0)?;
    open_console();
    mount_pseudo("proc", Path::new("/proc"), libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID)
}

/// Mounts the kernel's file system `fstype` at `target`, unless the kernel already has.
pub fn mount_pseudo(fstype: &str, target: &Path, flags: c_ulong) -> io::Result<()> {
    match mount(Path::new(fstype), target, fstype, flags, "") {
        Err(err) if err.raw_os_error() == Some(libc::EBUSY) => Ok(()),
        done => done,
    }
}

/// Gives the process the console for its standard streams, if it was started without any: what it
/// says there is how the host learns that it is ready, or why not.
fn open_console() {
    // SAFETY: asks about a descriptor that needn't be open.
    if unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_GETFD) } >= 0 {
        return;
    }
    // SAFETY: the path is a NUL-terminated string.
    let console = unsafe { libc::open(c"/dev/console".as_ptr(), libc::O_RDWR) };
    if console < 0 {
        // A guest without a console has nobody to tell.
        return;
    }
    for stream in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: `console` is open; the stream was not, so nothing of the process's is closed.
        unsafe { libc::dup2(console, stream) };
    }
    if console > libc::STDERR_FILENO {
        // SAFETY: `console` is this function's own, and its copies stay open.
        unsafe { libc::close(console) };
    }
}

fn mount(source: &Path, target: &Path, fstype: &str, flags: c_ulong, data: &str) -> io::Result<()> {
    std::fs::create_dir_all(target)?;
    let (source, target) = (path(source)?, path(target)?);
    let (fstype, data) = (CString::new(fstype)?, CString::new(data)?);
    let data_ptr: *const c_char = data.as_ptr();
    // SAFETY: every pointer is a NUL-terminated string that outlives the call.
    let mounted = unsafe {
        libc::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, data_ptr.cast())
    };
    if mounted == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn path(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}
