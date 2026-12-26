// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: as the host runs short, the governor takes the coldest memory of the daemon's cache and
//! its VMs' RAM, whichever it is of (`governor::reclaim`, board 14532): what it takes goes by when
//! guests last used it, not by whose it is.
//!
//! A VM reads a file on an XFS-DAX disk, whose pages are the daemon's cache, and fills as much RAM
//! of its own; then it keeps using one of the two. The host has plenty of memory: the shortage is
//! made by memory this process takes under a daemon told to leave a large headroom, and more of it
//! as reclaim ends the shortage (`Shortage`), since other cold memory goes first, such as what the
//! daemon's heap keeps of the file's writing. The daemon and the VM are under a cgroup of the case's
//! own, so that nothing of others' is taken in their place.
//!
//! 1. The file in use, the RAM left alone: the RAM is swapped out, and none of the file evicted, or
//!    it would be read in again at once. Other parts of the cache may go: nothing uses the file
//!    system's log, 64 MiB that mkfs.xfs wrote. Asked of the daemon's cgroup alone, the kernel would
//!    take the file.
//! 2. The RAM in use, which comes back and makes the shortage anew, the file left alone: the cache
//!    is swapped out and evicted, and the RAM stays. Asked of each VM's cgroup alone, as until
//!    2026-12-24, the kernel took the RAM, over and over, and never the cache.
//! 3. The file in use again, the host no longer short: what was taken of it comes back as the
//!    daemon's cache, which every VM using it shares, not as the VM's own copies. KVM's worker makes
//!    the VM a copy of each page it faults on (board 19891): VMs sharing an image had one each of all
//!    they came back to, until 2026-12-27.
//!
//! The guest checks each page's bytes as it uses it, those swapped and evicted since among them.

use macros::{guest, host};

pub struct TestSharedReclaim;

const MIB: u64 = 1 << 20;
/// The file's bytes, in the daemon's cache, and those of the RAM the guest fills.
const EACH: u64 = 384 * MIB;
/// The vsock port the guest hears on which of the two to use, and says that it does.
const PORT: u32 = 5090;
/// Says which VM the guest is: the one that writes the file, or the one that uses it.
const PHASE_ENV: &str = "CLADEFS_SHARED_RECLAIM_PHASE";

#[host]
mod host {
    use super::*;
    use crate::common::cladefs_guest_should_run;
    use crate::{ShouldRun, Test, TestSetup};

    impl Test for TestSharedReclaim {
        fn linux_only(&self) -> Option<&'static str> {
            Some("cgroups, whose memory the governor reclaims")
        }

        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<crate::rootfs::Image> {
            Some(crate::rootfs::Image::new(
                "FROM alpine:3.22\nRUN apk add --no-cache xfsprogs util-linux\n",
            ))
        }

        fn timeout_secs(&self) -> u64 {
            420
        }

        #[cfg(target_os = "linux")]
        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            linux::run(&test_setup)
        }

        #[cfg(not(target_os = "linux"))]
        fn start_vm(self: Box<Self>, _: TestSetup) -> anyhow::Result<()> {
            anyhow::bail!("Linux only")
        }
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use crate::cgroups::Cgroup;
        use crate::common::{
            ManagedDaemon, create_disk_cell, give_to_the_jail, setup_rootfs, spawn_governed_daemon,
            wait_closed,
        };
        use crate::measure::{HostMemory, meminfo, metrics_address};
        use crate::vm::Vm;
        use anyhow::{Context as _, ensure};
        use cladefs::cladefsd::governor;
        use std::ffi::{CString, OsStr};
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::path::{Path, PathBuf};
        use std::time::{Duration, Instant};

        const DISK: u64 = 1024 * MIB;
        /// How much the host is short of.
        const SHORT: u64 = 160 * MIB;
        /// The most taken again, to keep it so: all of the one left alone and as much of other cold
        /// memory, and nothing of the one in use.
        const AGAIN: u64 = 2 * EACH;
        /// Of the one left alone, what is to go at least.
        const TAKEN: u64 = 96 * MIB;
        /// Of the one in use, what may go at most.
        const SPARED: u64 = 16 * MIB;
        /// Of the file, all of which the guest came back to, what the VM may have copies of.
        const COPIED: u64 = 16 * MIB;
        /// What the host leaves unused while the shortage isn't made.
        const SLACK: u64 = 2048 * MIB;
        /// How long the governor may take, no VM stalling on memory.
        const WITHIN: Duration = Duration::from_secs(120);
        /// How long the kernel may say a VM stalls after it last did: an average over 10 s falls
        /// from all of the time to under the 0.01% it says in 92 s.
        const CALMS: Duration = Duration::from_secs(120);
        /// Past two of the governor's harvests of the cache (`governor::COLD_HARVEST_INTERVAL`).
        const HARVESTS: Duration = Duration::from_secs(12);

        /// The host's available memory.
        fn available() -> anyhow::Result<u64> {
            let host = meminfo(&std::fs::read_to_string("/proc/meminfo")?);
            host.get("MemAvailable").copied().context("no MemAvailable")
        }

        /// The memory this process takes so that the host has `at` bytes available.
        struct Shortage {
            at: u64,
            taken: Vec<Vec<u8>>,
            again: u64,
        }

        impl Shortage {
            fn new(at: u64) -> anyhow::Result<Self> {
                let now = available()?;
                ensure!(now > at, "the host has {} MiB, short already", now / MIB);
                let mut shortage = Self { at, taken: Vec::new(), again: 0 };
                shortage.take(now - at)?;
                Ok(shortage)
            }

            fn take(&mut self, bytes: u64) -> anyhow::Result<()> {
                // Each page written, so that it is there, and kept to the end.
                self.taken.push(std::hint::black_box(vec![1u8; usize::try_from(bytes)?]));
                Ok(())
            }

            /// Takes what reclaim made available since, [`AGAIN`] at most.
            fn hold(&mut self) -> anyhow::Result<()> {
                let more = available()?.saturating_sub(self.at).min(AGAIN - self.again);
                self.again += more;
                if more > 0 { self.take(more) } else { Ok(()) }
            }
        }

        /// The memory of the processes in a cgroup, as the kernel counts it: the VM's own RAM, in
        /// the VM process's, or the daemon's heap and cache, in the daemon's.
        struct Counted(PathBuf);

        impl Counted {
            fn of(pid: u32) -> anyhow::Result<Self> {
                let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
                let path = cgroup.trim().strip_prefix("0::/").context("no cgroup v2")?;
                Ok(Self(Path::new("/sys/fs/cgroup").join(path)))
            }

            /// Its bytes swapped out now.
            fn swapped(&self) -> anyhow::Result<u64> {
                let swapped = std::fs::read_to_string(self.0.join("memory.swap.current"))?;
                Ok(swapped.trim().parse()?)
            }

            /// Waits until the kernel no longer says that it stalls on memory, for which the
            /// governor asks nothing on its account.
            fn until_calm(&self) -> anyhow::Result<()> {
                let started = Instant::now();
                loop {
                    let said = std::fs::read_to_string(self.0.join("memory.pressure"))?;
                    let psi = governor::psi_of(&said).context("no memory pressure")?;
                    if !governor::reclaim::stalls(psi) {
                        eprintln!("shared-reclaim: calm in {:?}", started.elapsed());
                        return Ok(());
                    }
                    ensure!(started.elapsed() < CALMS, "still stalls on memory: {said}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }

            /// Its bytes brought back from swap so far: a VM's own RAM, and the cache's it uses.
            fn brought_back(&self) -> anyhow::Result<u64> {
                let stat = std::fs::read_to_string(self.0.join("memory.stat"))?;
                let faults = stat.lines().find_map(|line| line.strip_prefix("pgmajfault "));
                Ok(faults.context("no pgmajfault")?.parse::<u64>()? * 4096)
            }
        }

        /// The bytes of the daemon's cache that process `pid`, mapping it, has copies of its own of
        /// in memory.
        fn copied(pid: u32) -> anyhow::Result<u64> {
            let mappings = std::fs::read_to_string(format!("/proc/{pid}/smaps"))?;
            let (mut of_the_cache, mut kib) = (false, 0);
            for line in mappings.lines() {
                match line.split_whitespace().collect::<Vec<_>>()[..] {
                    ["Anonymous:", size, "kB"] if of_the_cache => kib += size.parse::<u64>()?,
                    [name, ..] if name.ends_with(':') => {}
                    // A mapping's first line: its addresses, and what it maps.
                    _ => of_the_cache = line.contains("memfd:cladefs-physical-memory"),
                }
            }
            Ok(kib << 10)
        }

        /// What the daemon's metric `name` says.
        fn metric(daemon: &HostMemory, name: &str) -> anyhow::Result<u64> {
            daemon.gauges()?.get(name).copied().with_context(|| format!("no {name}"))
        }

        /// The daemon's cache's bytes evicted so far as the kernel had swapped them out.
        fn harvested(daemon: &HostMemory) -> anyhow::Result<u64> {
            metric(daemon, "cladefsd_memory_kernel_cold_harvested_bytes_total")
        }

        /// The bytes read into the daemon's cache so far: once it holds all the guest uses, what
        /// was evicted while in use, whatever evicted it (board 19890).
        fn read_in(daemon: &HostMemory) -> anyhow::Result<u64> {
            Ok(metric(daemon, "cladefsd_page_in_bytes_total")?
                + metric(daemon, "cladefsd_fetched_bytes_total")?)
        }

        /// Keeps `shortage` until `taken` says at least [`TAKEN`]. Says what else gave: `others`'
        /// bytes swapped out.
        fn until_taken(
            what: &str,
            shortage: &mut Shortage,
            others: &[(&str, &Counted)],
            taken: impl Fn() -> anyhow::Result<u64>,
        ) -> anyhow::Result<()> {
            let started = Instant::now();
            loop {
                let bytes = taken()?;
                let within = started.elapsed();
                if bytes >= TAKEN || within >= WITHIN {
                    let mut said = format!("{what}, left alone, gave {} MiB", bytes / MIB);
                    for (whose, memory) in others {
                        said += &format!(", {whose} has {} MiB in swap", memory.swapped()? / MIB);
                    }
                    let again = shortage.again / MIB;
                    said +=
                        &format!(", in {within:?}; {again} MiB taken again to keep the host short");
                    ensure!(bytes >= TAKEN, "{said}");
                    eprintln!("shared-reclaim: {said}");
                    return Ok(());
                }
                shortage.hold()?;
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        /// The guest, told what to use.
        struct Guest {
            said: BufReader<UnixStream>,
            to: UnixStream,
        }

        impl Guest {
            /// Reads its next line, which must be `want`.
            fn hear(&mut self, want: &str) -> anyhow::Result<()> {
                let mut line = String::new();
                self.said.read_line(&mut line)?;
                ensure!(line.trim_end() == want, "the guest said {line:?}, not {want:?}");
                Ok(())
            }

            /// Has it use `what` from now on, all of it used once as this returns.
            fn use_only(&mut self, what: &str) -> anyhow::Result<()> {
                writeln!(self.to, "{what}")?;
                self.hear(what)
            }
        }

        fn vm(
            phase: &str,
            cell: cladefs::CellId,
            cladefsd: &Path,
            cgroup: &Path,
        ) -> anyhow::Result<Vm> {
            let mut vm = Vm::new(2, (EACH / MIB) as u32 + 384)?;
            vm.memory_backend(cladefsd);
            vm.guest_kernel()?;
            vm.cell_id_served("disk", cell, DISK, 0, cladefsd);
            vm.disk_window(DISK);
            vm.env(&CString::new(format!("{PHASE_ENV}={phase}"))?);
            vm.root_image(&format!("{phase}.rootfs.ext4"));
            vm.cgroup_within(cgroup);
            Ok(vm)
        }

        pub(super) fn run(test_setup: &TestSetup) -> anyhow::Result<()> {
            let case = &test_setup.test_case;
            let root = setup_rootfs(test_setup)?;
            // A Unix socket's path is short, and the jail's user reaches it.
            let sockets = tempfile::Builder::new().prefix("cladefs-shared").tempdir()?;
            std::fs::set_permissions(sockets.path(), std::fs::Permissions::from_mode(0o755))?;

            let available_before = available()?;
            ensure!(
                available_before > 2 * SLACK,
                "the host has {} MiB available: too little for this case",
                available_before / MIB
            );
            let headroom = available_before - SLACK;
            let over = Cgroup::new(case, None)?;
            let cladefsd = sockets.path().join("daemon.sock");
            let metrics = metrics_address()?;
            let daemon = spawn_governed_daemon(
                test_setup,
                &cladefsd,
                "daemon",
                &[
                    ("CLADEFSD_HEADROOM", OsStr::new(&headroom.to_string())),
                    ("CLADEFSD_FLOOR", OsStr::new(&(64 * MIB).to_string())),
                    ("CLADEFSD_METRICS", OsStr::new(&metrics.to_string())),
                ],
                Cgroup::within(over.path(), "daemon", None)?,
            )?;
            let daemon = ManagedDaemon::new(test_setup, daemon);
            let cache = HostMemory::new(daemon.id(), metrics);

            let cell = create_disk_cell(&cladefsd, DISK)?;
            let api = Vm::api_socket("write");
            vm("write", cell, &cladefsd, over.path())?
                .spawn_api(&root, case, "write", &api)?
                .wait_clean("write")?;
            wait_closed(&cladefsd, cell)?;

            let uds = sockets.path().join("use.vsock");
            let listen = PathBuf::from(format!("{}_{PORT}", uds.display()));
            let listener = UnixListener::bind(&listen)?;
            give_to_the_jail(&listen)?;
            let mut vm = vm("use", cell, &cladefsd, over.path())?;
            vm.vsock(&uds);
            let mut vm = vm.spawn_api(&root, case, "use", &Vm::api_socket("use"))?;
            let to = vm.accept_within(&listener, Some(Duration::from_secs(180)))?;
            let mut guest = Guest { said: BufReader::new(to.try_clone()?), to };
            let (ram, own) = (Counted::of(vm.pid())?, Counted::of(daemon.id())?);
            let others = [("the VM", &ram), ("the daemon", &own)];
            guest.hear("ready")?;

            guest.use_only("file")?;
            let mut shortage = Shortage::new(headroom - SHORT)?;
            let (used, had) = (ram.brought_back()?, read_in(&cache)?);
            until_taken("the VM's RAM", &mut shortage, &others, || ram.swapped())?;
            let used = ram.brought_back()? - used;
            eprintln!("shared-reclaim: {} MiB of the file swapped out, in use", used / MIB);
            std::thread::sleep(HARVESTS);
            let asked = metric(&cache, "cladefsd_vm_reclaim_bytes_total")?;
            ensure!(asked >= TAKEN, "the daemon says it reclaimed {} MiB", asked / MIB);
            let evicted = harvested(&cache)?;
            let in_use = read_in(&cache)? - had;
            eprintln!(
                "shared-reclaim: {} MiB of the cache evicted as cold, {} MiB evicted in use",
                evicted / MIB,
                in_use / MIB
            );
            ensure!(in_use <= SPARED, "{} MiB of the cache evicted, in use", in_use / MIB);

            guest.use_only("ram")?;
            ram.until_calm()?;
            let brought_back = ram.brought_back()?;
            shortage.again = 0;
            until_taken("the daemon's cache", &mut shortage, &others, || {
                Ok(harvested(&cache)? - evicted)
            })?;
            let again = ram.brought_back()? - brought_back;
            ensure!(again <= SPARED, "{} MiB of the VM's RAM swapped out, in use", again / MIB);

            // Evicted, the file reads as it was. No page is swapped out as its copies are counted.
            drop(shortage);
            guest.use_only("file")?;
            let copied = copied(vm.pid())?;
            eprintln!("shared-reclaim: the VM has copies of {} MiB of the file", copied / MIB);
            ensure!(copied <= COPIED, "the VM has copies of {} MiB of the file", copied / MIB);
            writeln!(guest.to, "done")?;
            vm.wait_clean("use")?;
            println!("OK");
            Ok(())
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use nix::libc;
    use std::ffi::CString;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::time::{Duration, Instant};

    const DEVICE: &str = "/dev/vext0";
    const MNT: &str = "/mnt/disk";
    const FILE: &str = "/mnt/disk/file";
    const PAGE: usize = 4096;

    /// The first word of page `page` of the file or the RAM, `salt` it: the rest is zeros, so that
    /// a page swapped out takes next to none of the host's memory.
    fn word(salt: u64, page: usize) -> u64 {
        salt ^ (page as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    /// Memory of [`EACH`] bytes, mapped for good, and its pages' words' salt.
    struct Region {
        base: *const u8,
        salt: u64,
    }

    impl Region {
        fn map(flags: libc::c_int, prot: libc::c_int, fd: libc::c_int, salt: u64) -> Self {
            // SAFETY: a new mapping, at an address the kernel chooses.
            let base =
                unsafe { libc::mmap(std::ptr::null_mut(), EACH as usize, prot, flags, fd, 0) };
            assert_ne!(base, libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
            Self { base: base.cast(), salt }
        }

        fn file() -> Self {
            assert!(crate::guest_dax::is_dax(FILE), "{FILE} is not DAX");
            let file = std::fs::File::open(FILE).unwrap();
            Self::map(libc::MAP_SHARED, libc::PROT_READ, file.as_raw_fd(), FILE_SALT)
        }

        fn ram() -> Self {
            let prot = libc::PROT_READ | libc::PROT_WRITE;
            let ram = Self::map(libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, prot, -1, RAM_SALT);
            for page in 0..EACH as usize / PAGE {
                // SAFETY: a page of the mapping, writable, which nothing else has yet.
                unsafe {
                    ram.base.add(page * PAGE).cast::<u64>().cast_mut().write(word(RAM_SALT, page))
                };
            }
            ram
        }

        /// Uses every page of it, checking it.
        fn sweep(&self) {
            for page in 0..EACH as usize / PAGE {
                // SAFETY: a page of the mapping, written before by none that runs now.
                let read = unsafe { self.base.add(page * PAGE).cast::<u64>().read_volatile() };
                assert_eq!(read, word(self.salt, page), "page {page} of {:#x}", self.salt);
            }
        }
    }

    const FILE_SALT: u64 = 0xf11e;
    const RAM_SALT: u64 = 0x4a11;

    fn mount() {
        std::fs::create_dir_all(MNT).unwrap();
        let (source, target) = (CString::new(DEVICE).unwrap(), CString::new(MNT).unwrap());
        // SAFETY: NUL-terminated strings, alive for the call.
        let ret = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                c"xfs".as_ptr(),
                0,
                c"dax=always".as_ptr().cast(),
            )
        };
        assert_eq!(ret, 0, "mounting {DEVICE}: {}", std::io::Error::last_os_error());
    }

    fn write_file() {
        let made = std::process::Command::new("mkfs.xfs")
            .args(["-q", "-f", "-b", "size=4096", DEVICE])
            .stdout(std::io::stderr())
            .status()
            .unwrap();
        assert!(made.success(), "mkfs.xfs: {made}");
        mount();
        let mut file = std::fs::File::create(FILE).unwrap();
        let mut chunk = vec![0u8; 256 * PAGE];
        for first in (0..EACH as usize / PAGE).step_by(256) {
            for (page, bytes) in chunk.chunks_exact_mut(PAGE).enumerate() {
                bytes[..8].copy_from_slice(&word(FILE_SALT, first + page).to_ne_bytes());
            }
            file.write_all(&chunk).unwrap();
        }
        file.sync_all().unwrap();
        drop(file);
        let target = CString::new(MNT).unwrap();
        // SAFETY: a NUL-terminated string, alive for the call.
        let ret = unsafe { libc::umount(target.as_ptr()) };
        assert_eq!(ret, 0, "umount: {}", std::io::Error::last_os_error());
    }

    /// Whether the host says something, or hung up, within `wait`.
    fn host_speaks(host: &std::fs::File, wait: Duration) -> bool {
        let mut polled = libc::pollfd { fd: host.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one pollfd, alive for the call.
        let ready = unsafe { libc::poll(&mut polled, 1, wait.as_millis() as libc::c_int) };
        assert!(ready >= 0, "poll: {}", std::io::Error::last_os_error());
        ready > 0
    }

    /// Uses one of the two over and over, the one the host said last. One thread does both, so that
    /// a page found wrong, or the host gone, ends the guest, and the host's wait for it.
    fn use_as_told() {
        mount();
        let (file, ram) = (Region::file(), Region::ram());
        file.sweep();
        ram.sweep();
        let mut host = crate::guest_dax::try_vsock_connect(PORT).expect("the host's listener");
        let mut told = BufReader::new(host.try_clone().unwrap());
        writeln!(host, "ready").unwrap();

        let mut using = &file;
        loop {
            using.sweep();
            // The host waits for each answer before it says more, so that none of it is in `told`.
            if !host_speaks(&host, Duration::from_millis(50)) {
                continue;
            }
            let mut line = String::new();
            told.read_line(&mut line).unwrap();
            using = match line.trim_end() {
                "file" => &file,
                "ram" => &ram,
                "done" => return,
                other => panic!("the host said {other:?}"),
            };
            using.sweep();
            host.write_all(line.as_bytes()).unwrap();
        }
    }

    impl Test for TestSharedReclaim {
        fn in_guest(self: Box<Self>) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !std::path::Path::new("/sys/block/vext0").exists() {
                assert!(Instant::now() < deadline, "no {DEVICE} 30 s after boot");
                std::thread::sleep(Duration::from_millis(10));
            }
            match std::env::var(PHASE_ENV).expect(PHASE_ENV).as_str() {
                "write" => write_file(),
                "use" => use_as_told(),
                phase => panic!("{PHASE_ENV}={phase}"),
            }
        }
    }
}
