// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Kills real VMs in the midst of their writes, inside Falsim (tools/falsim, suite `vm_crash`):
//! cladefs's Firecracker on a node with nested KVM, booting cladefs's guest kernel, whose
//! `virtio_extent` driver serves ext4 with `dax=always` from a disk cell's DAX window.
//!
//! - `cladefs-vm-crash host CONTROL_SOCK VM_SOCK VM_DIR WORK_DIR [--rounds N] [--steps N]`, on the
//!   node: has a first VM format a disk cell, tells Falsim to fork its branches there, then boots a
//!   VM a round on the disk, and kills its VM process (SIGKILL) at a moment the branch draws. The
//!   last round's VM only checks.
//! - As process 1, in the VM: formats the disk if asked to, checks it against every step the host
//!   was told of, then takes more, telling the host of each on the console once it is durable.
//!
//! A step is a function of the seed and its number, so what the disk must hold follows from how many
//! steps the host heard of, and nothing else crosses a crash. A disk cell of the default fsync level
//! (`FSYNC_LEVEL_ORDERED`) keeps what its guest synced when the VM process dies, though not when the
//! daemon does: hence only VM processes are killed here.

/// The steps, and what a disk holds after some of them: the same on the host and in the VM.
#[cfg(all(target_os = "linux", not(madsim)))]
mod model {
    pub const FILES: u64 = 4;
    pub const PAGES: u64 = 96;
    pub const PAGE: usize = 4096;
    const WORDS: usize = PAGE / 8;

    /// How a step writes its pages, and makes them durable.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum How {
        /// `pwrite`, then `fdatasync`.
        Write,
        /// Stores to a shared mapping, then `msync`: the driver hears of these from the page
        /// tables' dirty bits alone.
        Map,
        /// The whole file anew under another name, synced, then renamed over the old one, and
        /// the directory synced: all of it is there after a crash, or none.
        Replace,
    }

    #[derive(Clone, Copy, Debug)]
    pub struct Step {
        pub file: u64,
        pub first: u64,
        pub pages: u64,
        pub how: How,
    }

    fn mix(mut x: u64) -> u64 {
        // SplitMix64's finalizer.
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    /// Step `number`, from 1 on.
    pub fn step(seed: u64, number: u64) -> Step {
        let drawn = mix(seed ^ mix(number));
        let file = drawn % FILES;
        let how = match (drawn >> 8) % 8 {
            0 => How::Replace,
            1..=3 => How::Write,
            _ => How::Map,
        };
        if how == How::Replace {
            return Step { file, first: 0, pages: PAGES, how };
        }
        // Mostly a few pages, at times many: runs of dirty pages short and long.
        let most = if (drawn >> 16).is_multiple_of(4) { 32 } else { 4 };
        let pages = 1 + (drawn >> 24) % most;
        Step { file, first: (drawn >> 32) % (PAGES - pages + 1), pages, how }
    }

    /// Word `word` of page `page` of file `file` as step `number` left it: zero for none.
    fn word(seed: u64, number: u64, file: u64, page: u64, word: usize) -> u64 {
        if number == 0 {
            return 0;
        }
        mix(seed ^ mix(number) ^ mix((file << 48) | (page << 16) | word as u64))
    }

    pub fn fill(into: &mut [u8], seed: u64, number: u64, file: u64, page: u64) {
        for (at, bytes) in into.chunks_exact_mut(8).enumerate() {
            bytes.copy_from_slice(&word(seed, number, file, page, at).to_le_bytes());
        }
    }

    /// What a page the step in flight may have reached was found to hold.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Found {
        Before,
        After,
        Mixed,
    }

    /// Checks page `page` of `file`, last written by step `number`, and perhaps by `in_flight`
    /// after it: the words that are neither's, as an error.
    pub fn check(
        got: &[u8],
        seed: u64,
        number: u64,
        in_flight: Option<u64>,
        file: u64,
        page: u64,
    ) -> Result<Found, String> {
        let (mut before, mut after) = (0, 0);
        for (at, bytes) in got.chunks_exact(8).enumerate() {
            let is = u64::from_le_bytes(bytes.try_into().expect("8 bytes"));
            let was = word(seed, number, file, page, at);
            if is == was {
                before += 1;
            } else if in_flight.is_some_and(|new| is == word(seed, new, file, page, at)) {
                after += 1;
            } else {
                return Err(format!(
                    "file {file} page {page} word {at} is {is:#018x}, not {was:#018x} of step \
                     {number}{}",
                    in_flight.map_or_else(String::new, |new| format!(", nor step {new}'s"))
                ));
            }
        }
        assert_eq!(before + after, WORDS);
        Ok(match (before, after) {
            (_, 0) => Found::Before,
            (0, _) => Found::After,
            _ => Found::Mixed,
        })
    }

    /// The step that last wrote each page of each file, of steps 1 to `steps`.
    pub fn last_steps(seed: u64, steps: u64) -> Vec<Vec<u64>> {
        let mut last = vec![vec![0; PAGES as usize]; FILES as usize];
        for number in 1..=steps {
            let Step { file, first, pages, .. } = step(seed, number);
            last[file as usize][first as usize..(first + pages) as usize].fill(number);
        }
        last
    }
}

/// What the VM says on its console, a line each, and the host reads.
#[cfg(all(target_os = "linux", not(madsim)))]
mod says {
    /// Its disk is there, and about to be mounted, the log replayed.
    pub const MOUNTING: &str = "VM MOUNTING";
    /// The disk holds what it must.
    pub const CHECKED: &str = "VM CHECKED";
    /// `K`: when `may_lose=1`, the highest ordered step `k <= durable` the disk matched.
    pub const CHECKED_AT: &str = "VM CHECKED_AT ";
    /// `STEP`: a step is durable.
    pub const DURABLE: &str = "VM DURABLE ";
    /// The disk failed with EIO/EROFS (an expected consequence of an injected daemon/upload fault).
    pub const DISK_FAILED: &str = "VM DISK_FAILED ";
    /// It came to all the steps it was asked for, and waits to be killed.
    pub const IDLE: &str = "VM IDLE";
    /// Something Falsim's explorer is to count as reached.
    pub const PROBE: &str = "VM PROBE ";
    /// Something is wrong.
    pub const FAILED: &str = "VM FAILED ";
}

#[cfg(all(target_os = "linux", not(madsim)))]
mod guest {
    use super::model::{self, FILES, Found, How, PAGE, PAGES, Step};
    use super::says;
    use anyhow::{Context, Result, bail, ensure};
    use std::ffi::CString;
    use std::fs::{File, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const DEVICE: &str = "/dev/vext0";
    const MOUNT: &str = "/mnt";

    struct Given {
        /// Whether to make the disk's file system first: 1 or 0.
        format: u64,
        seed: u64,
        /// The steps the host heard of.
        durable: u64,
        /// The steps to take now.
        steps: u64,
        /// Whether the previous round's disk failed (`1`), allowing an ordered prefix `k <= durable`.
        may_lose: bool,
        /// Whether the host attached `/dev/falsim-sdk` as a virtio-pmem device (`1`).
        has_sdk: bool,
        /// Reboot cleanly once `steps` complete instead of sleeping to be killed.
        exit_after: bool,
    }

    /// Says `line` on the serial console, which has left the VM once this returns.
    fn say(line: &str) -> Result<()> {
        let mut console = OpenOptions::new().write(true).open("/dev/ttyS0")?;
        writeln!(console, "{line}")?;
        // SAFETY: a plain system call on an open descriptor.
        ensure!(unsafe { libc::tcdrain(console.as_raw_fd()) } == 0, last_error("tcdrain"));
        Ok(())
    }

    fn last_error(what: &str) -> String {
        format!("{what}: {}", std::io::Error::last_os_error())
    }

    fn mount(source: &str, target: &str, kind: &str, options: &str) -> Result<()> {
        std::fs::create_dir_all(target)?;
        let [source_c, target_c, kind_c, options_c] =
            [source, target, kind, options].map(|text| CString::new(text).expect("no NUL"));
        // SAFETY: NUL-terminated strings, alive for the call.
        let ret = unsafe {
            libc::mount(
                source_c.as_ptr(),
                target_c.as_ptr(),
                kind_c.as_ptr(),
                0,
                options_c.as_ptr().cast(),
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("mount({source:?} -> {target:?})"));
        }
        Ok(())
    }

    fn is_disk_io_error(err: &anyhow::Error) -> bool {
        err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
                .is_some_and(|code| code == libc::EIO || code == libc::EROFS)
        })
    }

    /// Mounts Falsim's virtio-pmem SDK image (`/dev/falsim-sdk`) at `/falsim` with DAX so
    /// `bucket_cell::buggify` writes probes and assertions directly into the outer node's region.
    /// Skips the 128 MiB `disk` pmem device (`262144` sectors) so the guest disk is never touched.
    fn mount_falsim_sdk(has_sdk: bool) {
        const DISK_SECTORS: u64 = (128 << 20) / 512;
        if !has_sdk {
            return;
        }
        for idx in 0..8 {
            let sys_size = format!("/sys/block/pmem{idx}/size");
            let Ok(text) = std::fs::read_to_string(&sys_size) else { continue };
            let Ok(sectors) = text.trim().parse::<u64>() else { continue };
            if sectors == 0 || sectors == DISK_SECTORS {
                continue;
            }
            let dev = format!("/dev/pmem{idx}");
            if mount(&dev, "/falsim", "ext4", "dax").is_ok() {
                if Path::new("/falsim/cov").exists() && Path::new("/falsim/mark").exists() {
                    bucket_cell::buggify::probe("vm_crash_guest_sdk_mounted");
                    return;
                }
                let target = CString::new("/falsim").expect("no NUL");
                // SAFETY: valid NUL-terminated mountpoint path.
                unsafe {
                    libc::umount2(target.as_ptr(), 0);
                }
            }
        }
    }

    fn given() -> Result<Given> {
        let line = std::fs::read_to_string("/proc/cmdline")?;
        let value = |name: &str| -> Result<u64> {
            let found = line.split_whitespace().find_map(|word| word.strip_prefix(name));
            found.with_context(|| format!("no {name} in {line:?}"))?.parse().context(line.clone())
        };
        let opt_value = |name: &str| -> Result<u64> {
            let Some(found) = line.split_whitespace().find_map(|word| word.strip_prefix(name))
            else {
                return Ok(0);
            };
            found.parse().context(line.clone())
        };
        Ok(Given {
            format: value("vm_crash.format=")?,
            seed: value("vm_crash.seed=")?,
            durable: value("vm_crash.durable=")?,
            steps: value("vm_crash.steps=")?,
            may_lose: opt_value("vm_crash.may_lose=")? != 0,
            has_sdk: opt_value("vm_crash.has_sdk=")? != 0,
            exit_after: opt_value("vm_crash.exit_after=")? != 0,
        })
    }

    fn path(file: u64) -> PathBuf {
        Path::new(MOUNT).join(format!("file{file}"))
    }

    fn sync_directory() -> Result<()> {
        Ok(File::open(MOUNT)?.sync_all()?)
    }

    /// Waits until the disk opens. Its node alone doesn't do: the kernel makes that first, and until
    /// it has added the disk itself, opening it is ENXIO.
    fn wait_for_disk() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut early = false;
        while let Err(error) = File::open(DEVICE) {
            match error.raw_os_error() {
                Some(libc::ENOENT) => {}
                Some(libc::ENXIO) => early = true,
                _ => return Err(error).context(DEVICE),
            }
            ensure!(Instant::now() < deadline, "{DEVICE} 30 s after boot: {error}");
            std::thread::sleep(Duration::from_micros(50));
        }
        if early {
            say(&format!("{}vm_crash_disk_node_early", says::PROBE))?;
        }
        Ok(())
    }

    /// Makes the disk's file system and its files, of zeros, all durable.
    fn format() -> Result<()> {
        let bytes = File::open(DEVICE)?.seek(SeekFrom::End(0))?;
        let made = std::process::Command::new("/bin/mke2fs")
            .args(ext4_layout::mke2fs_args(bytes, FILES))
            .args(["-q", "-F", DEVICE])
            .status()
            .context("running mke2fs")?;
        ensure!(made.success(), "mke2fs: {made}");
        mount(DEVICE, MOUNT, "ext4", "dax=always")?;
        for file in 0..FILES {
            let made = File::create(path(file))?;
            made.write_all_at(&vec![0; PAGES as usize * PAGE], 0)?;
            made.sync_all()?;
        }
        sync_directory()
    }

    /// Checks already-read `files` against step `k`, allowing for step `k + 1` in flight.
    fn check_at(
        files: &[Vec<u8>],
        seed: u64,
        k: u64,
    ) -> Result<Option<(How, &'static str)>, String> {
        let last = model::last_steps(seed, k);
        let next = k + 1;
        let Step { file: at, first, pages, how } = model::step(seed, next);
        let mut reached = Vec::new();
        for (file, held) in files.iter().enumerate() {
            let file_u64 = file as u64;
            for (page, got) in (0..PAGES).zip(held.chunks_exact(PAGE)) {
                let number = last[file][page as usize];
                let maybe = file_u64 == at && (first..first + pages).contains(&page);
                let found = model::check(got, seed, number, maybe.then_some(next), file_u64, page)?;
                if maybe {
                    reached.push(found);
                }
            }
        }
        let all = |found| reached.iter().all(|is| *is == found);
        let (none, whole) = (all(Found::Before), all(Found::After));
        if how == How::Replace && !none && !whole {
            return Err(format!("step {next} replaced a part of file {at}: {reached:?}"));
        }
        if k > 0 {
            let was = if none {
                "lost"
            } else if whole {
                "whole"
            } else {
                "partial"
            };
            Ok(Some((how, was)))
        } else {
            Ok(None)
        }
    }

    /// Checks every file against the steps the host heard of, allowing for the one that may have
    /// been under way after them. When `given.may_lose` is set (the previous round's disk failed
    /// under `FSYNC_LEVEL_ORDERED`), accepts any valid ordered prefix `k <= durable` (with `k + 1`
    /// possibly in part) and returns `k`.
    fn check(given: &Given) -> Result<u64> {
        let mut files = Vec::with_capacity(FILES as usize);
        for file in 0..FILES {
            let held = std::fs::read(path(file)).with_context(|| format!("reading file {file}"))?;
            ensure!(held.len() == PAGES as usize * PAGE, "file {file} is {} bytes", held.len());
            files.push(held);
        }
        let report_in_flight = |info: Option<(How, &'static str)>| -> Result<()> {
            if let Some((how, was)) = info {
                let how = match how {
                    How::Write => "write",
                    How::Map => "map",
                    How::Replace => "replace",
                };
                let probe = format!("vm_crash_{how}_in_flight_{was}");
                bucket_cell::buggify::probe(&probe);
                say(&format!("{}{probe}", says::PROBE))?;
            }
            Ok(())
        };
        match check_at(&files, given.seed, given.durable) {
            Ok(info) => {
                report_in_flight(info)?;
                Ok(given.durable)
            }
            Err(exact_err) if !given.may_lose => Err(anyhow::Error::msg(exact_err)),
            Err(exact_err) => {
                for k in (0..given.durable).rev() {
                    if let Ok(info) = check_at(&files, given.seed, k) {
                        bucket_cell::buggify::probe("vm_crash_failed_disk_prefix");
                        bucket_cell::buggify::probe("vm_crash_failed_disk_lost_ordered");
                        say(&format!("{}vm_crash_failed_disk_prefix", says::PROBE))?;
                        say(&format!("{}vm_crash_failed_disk_lost_ordered", says::PROBE))?;
                        report_in_flight(info)?;
                        return Ok(k);
                    }
                }
                bail!(
                    "failed disk held no valid ordered prefix 0..={} (at {}: {exact_err})",
                    given.durable,
                    given.durable
                );
            }
        }
    }

    fn take(seed: u64, number: u64) -> Result<()> {
        let Step { file, first, pages, how } = model::step(seed, number);
        let len = pages as usize * PAGE;
        let offset = first * PAGE as u64;
        let mut bytes = vec![0; len];
        for (page, into) in (first..).zip(bytes.chunks_exact_mut(PAGE)) {
            model::fill(into, seed, number, file, page);
        }
        let open = |at: &Path| OpenOptions::new().read(true).write(true).open(at);
        match how {
            How::Write => {
                let file = open(&path(file))?;
                file.write_all_at(&bytes, offset)?;
                file.sync_data()?;
            }
            How::Map => {
                let file = open(&path(file))?;
                // SAFETY: a new shared mapping of a file at least that long, which only this uses,
                // unmapped below; the copy stays within it.
                unsafe {
                    let mapped = libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        file.as_raw_fd(),
                        offset as libc::off_t,
                    );
                    ensure!(mapped != libc::MAP_FAILED, last_error("mmap"));
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast(), len);
                    if libc::msync(mapped, len, libc::MS_SYNC) != 0 {
                        let err = std::io::Error::last_os_error();
                        // Best-effort unmap while returning the msync error.
                        let _ = libc::munmap(mapped, len);
                        return Err(err).context("msync");
                    }
                    ensure!(libc::munmap(mapped, len) == 0, last_error("munmap"));
                }
            }
            How::Replace => {
                let new = Path::new(MOUNT).join("new");
                let made = File::create(&new)?;
                made.write_all_at(&bytes, offset)?;
                made.sync_all()?;
                std::fs::rename(&new, path(file))?;
                sync_directory()?;
            }
        }
        Ok(())
    }

    fn run() -> Result<()> {
        mount("proc", "/proc", "proc", "")?;
        mount("sysfs", "/sys", "sysfs", "")?;
        let given = given()?;
        mount_falsim_sdk(given.has_sdk);
        wait_for_disk()?;
        if given.format == 1 {
            format()?;
        } else {
            say(says::MOUNTING)?;
            mount(DEVICE, MOUNT, "ext4", "dax=always")?;
        }
        let checked_at = check(&given)?;
        say(&format!("{}{checked_at}", says::CHECKED_AT))?;
        say(says::CHECKED)?;
        // The step under way when the last VM died comes first: taken anew, it is whole.
        for number in checked_at + 1..=checked_at + given.steps {
            if let Err(error) = take(given.seed, number).with_context(|| format!("step {number}")) {
                if is_disk_io_error(&error) {
                    bucket_cell::buggify::probe("vm_crash_guest_eio");
                    say(&format!("{}vm_crash_guest_eio", says::PROBE))?;
                    say(&format!("{}{error:#}", says::DISK_FAILED))?;
                    // SAFETY: a plain system call.
                    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
                    bail!(last_error("reboot"));
                }
                return Err(error);
            }
            say(&format!("{}{number}", says::DURABLE))?;
        }
        say(says::IDLE)?;
        if given.steps == 0 || given.exit_after {
            // SAFETY: a plain system call.
            unsafe { libc::reboot(libc::RB_AUTOBOOT) };
            bail!(last_error("reboot"));
        }
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    /// Process 1 of the VM: it never returns, as the kernel panics then.
    pub fn main() -> ! {
        // The kernel has mounted no /dev for an initramfs, and may yet hold it from another mount.
        if let Err(error) = mount("dev", "/dev", "devtmpfs", "") {
            eprintln!("{error:#}");
        }
        let Err(error) = run() else { unreachable!("it ends the VM, or waits") };
        if is_disk_io_error(&error) {
            bucket_cell::buggify::probe("vm_crash_guest_eio");
            // A console that can't be written to has no reader to tell.
            let _ = say(&format!("{}vm_crash_guest_eio", says::PROBE));
            // A console that can't be written to has no reader to tell.
            let _ = say(&format!("{}{error:#}", says::DISK_FAILED));
        } else {
            // A console that can't be written to has no reader to tell.
            let _ = say(&format!("{}{error:#}", says::FAILED));
        }
        // SAFETY: a plain system call.
        unsafe { libc::reboot(libc::RB_AUTOBOOT) };
        panic!("{}", last_error("reboot"));
    }
}

#[cfg(all(target_os = "linux", not(madsim)))]
mod host {
    use super::says;
    use anyhow::{Context, Result, bail, ensure};
    use bucket_cell::buggify;
    use cladefs::cladefsd::control::{self, proto};
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const DISK_BYTES: u64 = 128 << 20;
    const MEMORY_BYTES: u64 = 192 << 20;
    /// The port of the disk's stream, as guest/tests has it: "FX", then the device's number.
    const STREAM_PORT: u32 = 0x4658_0000;
    /// A VM that says nothing for this long is hung.
    const QUIET: Duration = Duration::from_secs(20);

    pub struct Args {
        control: PathBuf,
        vms: PathBuf,
        /// Holds `vmlinux` and `initrd`.
        vm_dir: PathBuf,
        work: PathBuf,
        rounds: u64,
        steps: u64,
        vcpus: u64,
        daemon_log: Option<PathBuf>,
    }

    impl Args {
        pub fn parse(given: &[String]) -> Result<Self> {
            let [control, vms, vm_dir, work, options @ ..] = given else {
                bail!(
                    "usage: cladefs-vm-crash host CONTROL_SOCK VM_SOCK VM_DIR WORK_DIR \
                     [--rounds N] [--steps N] [--vcpus N] [--daemon-log PATH]"
                );
            };
            let [control, vms, vm_dir, work] = [control, vms, vm_dir, work].map(PathBuf::from);
            let mut args = Self {
                control,
                vms,
                vm_dir,
                work,
                rounds: 3,
                steps: 24,
                vcpus: 2,
                daemon_log: None,
            };
            for option in options.chunks(2) {
                match option {
                    [name, value] if name == "--rounds" => args.rounds = value.parse()?,
                    [name, value] if name == "--steps" => args.steps = value.parse()?,
                    [name, value] if name == "--vcpus" => args.vcpus = value.parse()?,
                    [name, value] if name == "--daemon-log" => {
                        args.daemon_log = Some(PathBuf::from(value));
                    }
                    other => bail!("unexpected {other:?}"),
                }
            }
            ensure!(args.rounds > 0 && args.steps > 0, "a round and a step at least");
            ensure!(args.vcpus >= 1, "--vcpus must be >= 1");
            Ok(args)
        }
    }

    pub struct RoundArgs {
        control: PathBuf,
        vms: PathBuf,
        vm_dir: PathBuf,
        work: PathBuf,
        cell: cladefs::CellId,
        seed: u64,
        durable: u64,
        steps: u64,
        vcpus: u64,
        format: bool,
        kill: bool,
        may_lose: bool,
        daemon_log: Option<PathBuf>,
    }

    impl RoundArgs {
        pub fn parse(given: &[String]) -> Result<Self> {
            let [control, vms, vm_dir, work, options @ ..] = given else {
                bail!(
                    "usage: cladefs-vm-crash host-round CONTROL_SOCK VM_SOCK VM_DIR WORK_DIR \
                     --cell T/ID --seed N --durable N --steps N [--vcpus N] [--format] [--kill] \
                     [--may-lose] [--daemon-log PATH]"
                );
            };
            let [control, vms, vm_dir, work] = [control, vms, vm_dir, work].map(PathBuf::from);
            let mut cell: Option<cladefs::CellId> = None;
            let mut seed = 0u64;
            let mut durable = 0u64;
            let mut steps = 0u64;
            let mut vcpus = 2u64;
            let mut format = false;
            let mut kill = false;
            let mut may_lose = false;
            let mut daemon_log = None;
            let mut i = 0;
            while i < options.len() {
                match options[i].as_str() {
                    "--format" => {
                        format = true;
                        i += 1;
                    }
                    "--kill" => {
                        kill = true;
                        i += 1;
                    }
                    "--may-lose" => {
                        may_lose = true;
                        i += 1;
                    }
                    flag @ ("--cell" | "--seed" | "--durable" | "--steps" | "--vcpus"
                    | "--daemon-log") => {
                        let value = options
                            .get(i + 1)
                            .with_context(|| format!("missing value for {flag}"))?;
                        match flag {
                            "--cell" => {
                                cell = Some(
                                    value
                                        .parse::<cladefs::CellId>()
                                        .map_err(anyhow::Error::msg)
                                        .with_context(|| format!("invalid cell {value:?}"))?,
                                );
                            }
                            "--seed" => seed = value.parse()?,
                            "--durable" => durable = value.parse()?,
                            "--steps" => steps = value.parse()?,
                            "--vcpus" => vcpus = value.parse()?,
                            "--daemon-log" => daemon_log = Some(PathBuf::from(value)),
                            _ => unreachable!(),
                        }
                        i += 2;
                    }
                    other => bail!("unexpected flag {other:?}"),
                }
            }
            let cell = cell.context("missing --cell TENANT/ID")?;
            ensure!(vcpus >= 1, "--vcpus must be >= 1");
            Ok(Self {
                control,
                vms,
                vm_dir,
                work,
                cell,
                seed,
                durable,
                steps,
                vcpus,
                format,
                kill,
                may_lose,
                daemon_log,
            })
        }
    }

    /// When a round's VM is killed.
    #[derive(Clone, Copy, Debug)]
    enum KillAt {
        /// So long after it began to mount the disk, replaying its log.
        Mounting(Duration),
        /// So long after it said so many of its steps were durable.
        Step(u64, Duration),
    }

    impl KillAt {
        /// Drawn from Falsim's branch, so that each branch kills elsewhere.
        fn draw(steps: u64) -> Self {
            if buggify::below(4) == 0 {
                return Self::Mounting(Duration::from_micros(buggify::below(20_000)));
            }
            let after = Duration::from_micros(buggify::below(3_000));
            Self::Step(1 + buggify::below(steps), after)
        }
    }

    /// A line of a VM's console.
    struct Line {
        text: String,
        /// Whether it was said to its end. The kill may cut the last one short, and what is there of
        /// a step's number may then be another step's.
        whole: bool,
    }

    /// A VM, killed when dropped.
    struct Vm {
        process: Child,
        lines: mpsc::Receiver<std::io::Result<Line>>,
    }

    impl Drop for Vm {
        fn drop(&mut self) {
            // Dead already, or killed by this: either way the wait reaps it.
            let _ = self.process.kill();
            // Nothing is left to do about a child that can't be reaped.
            let _ = self.process.wait();
        }
    }

    impl Vm {
        /// Its console's next line, or none once it has ended.
        fn line(&self) -> Result<Option<Line>> {
            match self.lines.recv_timeout(QUIET) {
                Ok(line) => Ok(Some(line.context("reading the VM's console")?)),
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
                Err(mpsc::RecvTimeoutError::Timeout) => bail!("the VM said nothing for {QUIET:?}"),
            }
        }
    }

    type Client = proto::cladefsd_client::CladefsdClient<tonic::transport::Channel>;

    const FALSIM_SDK_DEV: &str = "/dev/falsim-sdk";

    fn has_falsim_sdk() -> bool {
        Path::new(FALSIM_SDK_DEV).exists()
    }

    fn is_transient_boot_open_error(work: &Path) -> bool {
        // Missing or unreadable firecracker.log simply means no retryable open error was logged.
        let Ok(log) = std::fs::read_to_string(work.join("firecracker.log")) else {
            return false;
        };
        let open_line = log.contains("Cannot create extent-store device:")
            || log.contains("memory backend")
            || log.contains("ServeMemory");
        open_line
            && (log.contains("EIO")
                || log.contains("EAGAIN")
                || log.contains("EBUSY")
                || log.contains("ENOSPC")
                || log.contains("ECONNABORTED")
                || log.contains("ETIMEDOUT")
                || log.contains("Connection reset")
                || log.contains("Broken pipe"))
    }

    fn firecracker_log_tail(work: &Path) -> String {
        // Missing or unreadable firecracker.log simply leaves no extra diagnostic tail.
        let Ok(log) = std::fs::read_to_string(work.join("firecracker.log")) else {
            return String::new();
        };
        let lines: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(6);
        if lines[start..].is_empty() {
            String::new()
        } else {
            format!("; firecracker.log=[{}]", lines[start..].join(" | "))
        }
    }

    fn is_transient_boot_rpc_error(err: &anyhow::Error) -> bool {
        for cause in err.chain() {
            if let Some(status) = cause.downcast_ref::<tonic::Status>() {
                if matches!(
                    control::errno(status),
                    Some(
                        cladefs::Errno::ENOSPC
                            | cladefs::Errno::EIO
                            | cladefs::Errno::EAGAIN
                            | cladefs::Errno::EBUSY
                            | cladefs::Errno::ETIMEDOUT
                            | cladefs::Errno::ECONNABORTED
                    )
                ) {
                    return true;
                }
                if matches!(
                    status.code(),
                    tonic::Code::Unavailable
                        | tonic::Code::ResourceExhausted
                        | tonic::Code::Cancelled
                        | tonic::Code::DeadlineExceeded
                        | tonic::Code::Aborted
                ) {
                    return true;
                }
            }
        }
        false
    }

    fn log_len(path: Option<&Path>) -> u64 {
        // The daemon log may not exist yet before the first write; 0 starts scanning from byte 0.
        path.and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len())
    }

    fn daemon_log_saw_failure(path: Option<&Path>, from_offset: u64) -> bool {
        let Some(path) = path else { return false };
        let Ok(bytes) = std::fs::read(path) else { return false };
        let start = (from_offset as usize).min(bytes.len());
        let tail = String::from_utf8_lossy(&bytes[start..]);
        tail.contains("cladefs: uploading cell ")
            || tail.contains("making a cell's commits durable (halted/failed)")
    }

    struct BootSpec<'a> {
        vms: &'a Path,
        vm_dir: &'a Path,
        work: &'a Path,
        vcpus: u64,
    }

    async fn boot(
        spec: &BootSpec<'_>,
        client: &mut Client,
        disk: cladefs::CellId,
        line: &str,
    ) -> Result<Vm> {
        let made = client
            .create_cell(proto::CreateCellRequest {
                capacity: MEMORY_BYTES,
                kind: proto::CellKind::Memory.into(),
                ephemeral: true,
                ..Default::default()
            })
            .await
            .context("creating the VM's memory cell")?
            .into_inner();
        let memory = cladefs::CellId { tenant: made.tenant, id: made.cell };
        let backend = spec.work.join("memory.sock");
        let vsock = spec.work.join("vsock");
        let stream = spec.work.join(format!("vsock_{STREAM_PORT}"));
        for stale in [&backend, &vsock, &stream] {
            match std::fs::remove_file(stale) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error).with_context(|| format!("removing {}", stale.display()));
                }
                _ => {}
            }
        }
        if let Err(err) = client
            .serve_memory(proto::ServeMemoryRequest {
                tenant: memory.tenant,
                cell: memory.id,
                socket: path(&backend)?,
                persist_deadline_ms: 60_000,
                connect_deadline_ms: 60_000,
                ..Default::default()
            })
            .await
        {
            // Best-effort cleanup of the ephemeral memory cell when `serve_memory` fails so
            // transient BUGGIFY retries do not leak ephemeral cells on the daemon.
            let _ = client
                .delete_cell(proto::DeleteCellRequest { tenant: memory.tenant, cell: memory.id })
                .await;
            return Err(err).context("serving the VM's memory");
        }
        let has_sdk = has_falsim_sdk();
        let mut pmem = vec![serde_json::json!({ "id": "disk", "size_mib": DISK_BYTES >> 20 })];
        if has_sdk {
            pmem.push(serde_json::json!({ "id": "falsim", "path_on_host": FALSIM_SDK_DEV }));
        }
        // `reboot=t`, a triple fault: the vCPU leaves KVM, and its thread ends the VM.
        // Falsim 5d089c0c makes an inner CPU that sends a SIPI wait until its target starts, so
        // multi-vCPU Firecracker guests boot deterministically and exercise guest SMP races.
        let config = serde_json::json!({
            "boot-source": {
                "kernel_image_path": spec.vm_dir.join("vmlinux"),
                "initrd_path": spec.vm_dir.join("initrd"),
                "boot_args": format!(
                    "console=ttyS0 loglevel=4 reboot=t panic=-1 8250.nr_uarts=1 i8042.noaux \
                     i8042.nomux i8042.dumbkbd softlockup_panic=1 rdinit=/init \
                     vm_crash.has_sdk={} {line}",
                    u8::from(has_sdk),
                ),
            },
            "machine-config": { "vcpu_count": spec.vcpus, "mem_size_mib": MEMORY_BYTES >> 20 },
            "drives": [],
            "memory-backend": { "backend_type": "Mappings", "backend_path": backend },
            "vsock": { "guest_cid": 3, "uds_path": vsock },
            "pmem": pmem,
            "cladefs": [{
                "id": "disk",
                "tag": "disk",
                "path_on_host": disk.to_string(),
                "capacity": DISK_BYTES,
                "cladefsd_socket": spec.vms,
                "disk": true,
                "stream": { "port": STREAM_PORT, "listener": stream },
            }],
        });
        let config_path = spec.work.join("vm.json");
        std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;
        let log = spec.work.join("firecracker.log");
        std::fs::File::create(&log)?;
        let mut process = Command::new("/bin/firecracker")
            .args(["--no-api", "--enable-pci", "--level", "Info", "--config-file"])
            .arg(&config_path)
            .arg("--log-path")
            .arg(&log)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting Firecracker")?;
        let console = process.stdout.take().context("its console")?;
        let (tell, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut console = BufReader::new(console);
            loop {
                let mut line = Vec::new();
                let read = console.read_until(b'\n', &mut line);
                if matches!(read, Ok(0)) {
                    break;
                }
                let failed = read.is_err();
                let line = read.map(|_| Line {
                    text: String::from_utf8_lossy(&line).trim_end().to_owned(),
                    whole: line.last() == Some(&b'\n'),
                });
                if tell.send(line).is_err() || failed {
                    break;
                }
            }
        });
        Ok(Vm { process, lines })
    }

    fn path(path: &Path) -> Result<String> {
        Ok(path.to_str().context("a path of UTF-8")?.to_owned())
    }

    struct FollowOutcome {
        checked_at: u64,
        durable: u64,
        disk_failed: bool,
    }

    /// Validates how the VM exited once its console has been drained.
    ///
    /// Succeeds when we killed the VM with `SIGKILL` (`killed && of_itself.is_none()`), when the
    /// guest reported `says::DISK_FAILED` and exited via `reboot=t` (including if it exited during
    /// `kill_after`'s sleep before `SIGKILL` landed), or when an unkilled round completed its check
    /// and exited via `reboot=t`.
    fn validate_vm_exit(
        killed: bool,
        disk_failed: bool,
        checked: bool,
        expect_kill: bool,
        of_itself: Option<std::process::ExitStatus>,
        waited: impl FnOnce() -> Result<std::process::ExitStatus>,
    ) -> Result<()> {
        if killed {
            if let Some(ended) = of_itself {
                if disk_failed {
                    ensure!(ended.code().is_some(), "Firecracker died after disk failure: {ended}");
                } else {
                    bail!("the VM ended before it was killed: {ended}");
                }
            }
        } else if disk_failed {
            let ended = waited()?;
            ensure!(ended.code().is_some(), "Firecracker died after disk failure: {ended}");
        } else if expect_kill {
            let ended = waited()?;
            bail!("the VM ended before it was killed: {ended}");
        } else {
            let ended = waited()?;
            ensure!(checked, "the VM ended without a check: {ended}");
            // It exits with an error after the guest's triple fault (`reboot=t`), but it exits.
            ensure!(ended.code().is_some(), "Firecracker died: {ended}");
        }
        Ok(())
    }

    /// Follows a round's VM until it is killed, reports a disk failure, or ends of itself where
    /// `kill` is none: returns the checked prefix, the durable steps heard, and whether the disk
    /// failed during the round.
    fn follow(vm: &mut Vm, durable: u64, kill: Option<KillAt>) -> Result<FollowOutcome> {
        let mut checked_at = durable;
        let mut heard = durable;
        let mut checked = false;
        let mut disk_failed = false;
        // How it ended, if of itself after all: said only once its console was read to the end, as
        // what the VM says there tells more.
        let mut of_itself = None;
        let mut kill_after = |vm: &mut Vm, after: Duration| -> Result<()> {
            std::thread::sleep(after);
            of_itself = vm.process.try_wait()?;
            if of_itself.is_none() {
                vm.process.kill()?;
                of_itself =
                    Some(vm.process.wait()?).filter(|at| at.signal() != Some(libc::SIGKILL));
            }
            Ok(())
        };
        let mut killed = false;
        while let Some(Line { text: line, whole }) = vm.line()? {
            // The kernel's messages share the console, and may come before a line of the VM's.
            let said = line.find("VM ").map_or("", |at| &line[at..]);
            if let Some(why) = said.strip_prefix(says::FAILED) {
                bail!("{why}{}", if whole { "" } else { " (cut short)" });
            } else if !whole {
                // Of the VM's words, only a failure begins as FAILED does.
                ensure!(!said.starts_with("VM F"), "the VM was failing: {line:?}");
            } else if let Some(why) = said.strip_prefix(says::DISK_FAILED) {
                println!("guest disk failed (expected under injected faults): {why}");
                disk_failed = true;
            } else if let Some(probe) = said.strip_prefix(says::PROBE) {
                buggify::probe(probe);
            } else if let Some(number) = said.strip_prefix(says::CHECKED_AT) {
                let k: u64 = number.parse().with_context(|| line.clone())?;
                ensure!(k <= durable, "checked_at {k} exceeded durable {durable}");
                checked_at = k;
                heard = k;
            } else if let Some(number) = said.strip_prefix(says::DURABLE) {
                let number: u64 = number.parse().with_context(|| line.clone())?;
                ensure!(number == heard + 1, "step {number} said durable after step {heard}");
                heard = number;
            } else if said == says::CHECKED {
                checked = true;
                if checked_at > 0 {
                    // explore.ts wants it reached: a run without it checked empty disks alone.
                    buggify::probe("vm_crash_steps_checked");
                }
            } else if !said.starts_with("VM ") {
                println!("console: {line}");
            }
            if killed || disk_failed {
                // What it had said by then; the console ends with it.
                continue;
            }
            match kill {
                Some(KillAt::Mounting(after)) if said == says::MOUNTING => {
                    kill_after(vm, after)?;
                    killed = true;
                    buggify::probe("vm_crash_killed_mounting");
                }
                Some(KillAt::Step(step, after)) if heard >= checked_at + step => {
                    kill_after(vm, after)?;
                    killed = true;
                    buggify::probe("vm_crash_killed_writing");
                }
                _ => {}
            }
        }
        validate_vm_exit(killed, disk_failed, checked, kill.is_some(), of_itself, || {
            Ok(vm.process.wait()?)
        })?;
        Ok(FollowOutcome { checked_at, durable: heard, disk_failed })
    }

    /// Runs one VM attempt, retrying when daemon boot RPCs (`create_cell`/`serve_memory`) or
    /// Firecracker's initial open fail due to injected transient daemon faults.
    fn run_vm_with_open_retry(
        calls: &tokio::runtime::Runtime,
        spec: &BootSpec<'_>,
        client: &mut Client,
        disk: cladefs::CellId,
        line: &str,
        durable: u64,
        kill: Option<KillAt>,
    ) -> Result<FollowOutcome> {
        const MAX_OPEN_RETRIES: u32 = 8;
        for attempt in 1..=MAX_OPEN_RETRIES {
            let mut vm = match calls.block_on(boot(spec, client, disk, line)) {
                Ok(vm) => vm,
                Err(err) if attempt < MAX_OPEN_RETRIES && is_transient_boot_rpc_error(&err) => {
                    buggify::probe("vm_crash_boot_rpc_retry");
                    println!(
                        "retrying VM boot after transient daemon RPC error \
                         (attempt {attempt}/{MAX_OPEN_RETRIES}): {err:#}"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                Err(err) => return Err(err),
            };
            let result = follow(&mut vm, durable, kill);
            drop(vm);
            match result {
                Ok(outcome) => return Ok(outcome),
                Err(err)
                    if attempt < MAX_OPEN_RETRIES && is_transient_boot_open_error(spec.work) =>
                {
                    buggify::probe("vm_crash_boot_open_retry");
                    println!(
                        "retrying VM boot after transient daemon open error (attempt {attempt}/{MAX_OPEN_RETRIES}): {err:#}"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let tail = firecracker_log_tail(spec.work);
                    if tail.is_empty() {
                        return Err(err);
                    }
                    bail!("{err:#}{tail}");
                }
            }
        }
        unreachable!("loop returns on final attempt")
    }

    pub fn run_round(args: &RoundArgs) -> Result<()> {
        let calls = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let mut client =
            calls.block_on(control::connect(&args.control)).context("connecting to cladefsd")?;
        let spec =
            BootSpec { vms: &args.vms, vm_dir: &args.vm_dir, work: &args.work, vcpus: args.vcpus };
        let kill = args.kill.then(|| KillAt::draw(args.steps.max(1)));
        let line = format!(
            "vm_crash.format={} vm_crash.seed={} vm_crash.durable={} vm_crash.steps={} \
             vm_crash.may_lose={} vm_crash.exit_after={}",
            u8::from(args.format),
            args.seed,
            args.durable,
            args.steps,
            u8::from(args.may_lose),
            u8::from(!args.kill),
        );
        let log_before = log_len(args.daemon_log.as_deref());
        let outcome = run_vm_with_open_retry(
            &calls,
            &spec,
            &mut client,
            args.cell,
            &line,
            args.durable,
            kill,
        )?;
        let disk_failed =
            outcome.disk_failed || daemon_log_saw_failure(args.daemon_log.as_deref(), log_before);
        println!(
            "VM_ROUND_RESULT checked_at={} durable={} disk_failed={}",
            outcome.checked_at,
            outcome.durable,
            u8::from(disk_failed),
        );
        Ok(())
    }

    pub fn run(args: &Args) -> Result<()> {
        let began = Instant::now();
        // For the calls to the daemon alone: following a VM's console blocks this thread.
        let calls = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let mut client =
            calls.block_on(control::connect(&args.control)).context("connecting to cladefsd")?;
        const MAX_CREATE_RETRIES: u32 = 8;
        let made = {
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                match calls
                    .block_on(client.create_cell(proto::CreateCellRequest {
                        capacity: DISK_BYTES,
                        kind: proto::CellKind::Disk.into(),
                        ..Default::default()
                    }))
                    .context("creating the disk cell")
                {
                    Ok(resp) => break resp.into_inner(),
                    Err(err)
                        if attempt < MAX_CREATE_RETRIES && is_transient_boot_rpc_error(&err) =>
                    {
                        println!(
                            "retrying disk cell creation after transient error \
                             (attempt {attempt}/{MAX_CREATE_RETRIES}): {err:#}"
                        );
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(err) => return Err(err),
                }
            }
        };
        let disk = cladefs::CellId { tenant: made.tenant, id: made.cell };
        let spec =
            BootSpec { vms: &args.vms, vm_dir: &args.vm_dir, work: &args.work, vcpus: args.vcpus };
        let line = "vm_crash.format=1 vm_crash.seed=0 vm_crash.durable=0 vm_crash.steps=0 vm_crash.may_lose=0";
        run_vm_with_open_retry(&calls, &spec, &mut client, disk, line, 0, None)
            .context("formatting the disk")?;
        println!("formatted at {:?}", began.elapsed());
        buggify::setup_complete();
        let seed = buggify::below(u64::MAX);
        if seed != 0 {
            // explore.ts wants it reached: without it, every branch took the same steps.
            buggify::probe("vm_crash_seed_drawn");
        }
        let mut durable = 0;
        let mut may_lose = false;
        for round in 1..=args.rounds + 1 {
            let last = round > args.rounds;
            let kill = (!last).then(|| KillAt::draw(args.steps));
            let steps = if last { 0 } else { args.steps };
            println!(
                "round {round} at {:?}, seed {seed}: {durable} steps durable, may_lose={may_lose}, {kill:?}",
                began.elapsed()
            );
            let line = format!(
                "vm_crash.format=0 vm_crash.seed={seed} vm_crash.durable={durable} \
                 vm_crash.steps={steps} vm_crash.may_lose={}",
                u8::from(may_lose),
            );
            let log_before = log_len(args.daemon_log.as_deref());
            let outcome = run_vm_with_open_retry(
                &calls,
                &spec,
                &mut client,
                disk,
                &line,
                durable,
                kill,
            )
            .with_context(|| {
                format!("round {round}, seed {seed}, {durable} steps durable, may_lose={may_lose}")
            })?;
            let daemon_failed = daemon_log_saw_failure(args.daemon_log.as_deref(), log_before);
            durable = outcome.durable;
            may_lose = outcome.disk_failed || daemon_failed;
            println!(
                "round {round} done at {:?}: checked_at={} durable={} may_lose_next={may_lose}",
                began.elapsed(),
                outcome.checked_at,
                durable,
            );
        }
        println!("VM_CRASH_OK steps={durable} rounds={} in {:?}", args.rounds, began.elapsed());
        buggify::probe("vm_crash_done");
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn status_with_errno(code: tonic::Code, errno: cladefs::Errno, msg: &str) -> tonic::Status {
            let mut status = tonic::Status::new(code, msg);
            status.metadata_mut().insert(control::ERRNO, errno.raw().into());
            status
        }

        #[test]
        fn transient_boot_rpc_error_classifies_faults_and_rejects_fatal() {
            let enospc = anyhow::Error::new(status_with_errno(
                tonic::Code::ResourceExhausted,
                cladefs::Errno::ENOSPC,
                "disk full",
            ))
            .context("making the VM's memory cell");
            assert!(is_transient_boot_rpc_error(&enospc));

            let eio = anyhow::Error::new(status_with_errno(
                tonic::Code::Internal,
                cladefs::Errno::EIO,
                "buggify",
            ))
            .context("serving the VM's memory");
            assert!(is_transient_boot_rpc_error(&eio));

            let unavailable = anyhow::Error::new(tonic::Status::unavailable("daemon restarting"))
                .context("making the VM's memory cell");
            assert!(is_transient_boot_rpc_error(&unavailable));

            let einval = anyhow::Error::new(status_with_errno(
                tonic::Code::InvalidArgument,
                cladefs::Errno::EINVAL,
                "bad request",
            ))
            .context("serving the VM's memory");
            assert!(!is_transient_boot_rpc_error(&einval));

            let plain = anyhow::anyhow!("corrupt extent header");
            assert!(!is_transient_boot_rpc_error(&plain));
        }

        #[test]
        fn transient_boot_open_error_rejects_non_open_crashes() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("firecracker.log"),
                "Cannot create extent-store device: open failed: ENOSPC\n",
            )
            .unwrap();
            assert!(is_transient_boot_open_error(dir.path()));

            std::fs::write(
                dir.path().join("firecracker.log"),
                "memory backend handshake failed: Broken pipe\n",
            )
            .unwrap();
            assert!(is_transient_boot_open_error(dir.path()));

            std::fs::write(
                dir.path().join("firecracker.log"),
                "Unexpected exit reason on vcpu run: Shutdown\nFirecracker exiting with error.\n",
            )
            .unwrap();
            assert!(!is_transient_boot_open_error(dir.path()));
            assert!(firecracker_log_tail(dir.path()).contains("Unexpected exit reason"));
        }

        #[test]
        fn validate_vm_exit_handles_kill_and_disk_failed_races() {
            let exit_1 = std::process::ExitStatus::from_raw(1 << 8);
            let sigsegv = std::process::ExitStatus::from_raw(libc::SIGSEGV);
            let no_wait = || -> Result<std::process::ExitStatus> {
                unreachable!("wait must not be called when already killed");
            };

            // SIGKILL landed after a buffered DISK_FAILED line: accepted.
            assert!(validate_vm_exit(true, true, false, true, None, no_wait).is_ok());

            // Guest hit DISK_FAILED and exited via reboot=t during kill_after's sleep before
            // SIGKILL landed: accepted so the round continues with may_lose=true.
            assert!(validate_vm_exit(true, true, false, true, Some(exit_1), no_wait).is_ok());

            // Guest hit DISK_FAILED during kill_after's sleep but Firecracker died from a signal
            // instead of exiting cleanly: must still fail.
            assert!(validate_vm_exit(true, true, false, true, Some(sigsegv), no_wait).is_err());

            // VM exited on its own during kill_after's sleep WITHOUT reporting DISK_FAILED: must
            // fail loudly.
            assert!(validate_vm_exit(true, false, false, true, Some(exit_1), no_wait).is_err());

            // Unkilled round with DISK_FAILED and clean reboot=t exit: accepted.
            assert!(validate_vm_exit(false, true, false, true, None, || Ok(exit_1)).is_ok());

            // Expected kill but VM exited without DISK_FAILED before kill triggered: must fail.
            assert!(validate_vm_exit(false, false, false, true, None, || Ok(exit_1)).is_err());
        }
    }
}

#[cfg(all(target_os = "linux", not(madsim)))]
fn main() {
    if std::process::id() == 1 {
        guest::main();
    }
    let given: Vec<String> = std::env::args().skip(1).collect();
    let run = || -> anyhow::Result<()> {
        match given.first().map(String::as_str) {
            Some("host") => host::run(&host::Args::parse(&given[1..])?),
            Some("host-round") => host::run_round(&host::RoundArgs::parse(&given[1..])?),
            Some("draw-seed") => {
                let seed = bucket_cell::buggify::below(u64::MAX);
                if seed != 0 {
                    bucket_cell::buggify::probe("vm_crash_seed_drawn");
                }
                println!("{seed}");
                Ok(())
            }
            _ => anyhow::bail!("expected role 'host', 'host-round', or 'draw-seed'"),
        }
    };
    if let Err(error) = run() {
        bucket_cell::buggify::always_fail("vm_crash", &format!("{error:#}"));
        eprintln!("VM_CRASH_FAILED {error:#}");
        std::process::exit(1);
    }
}

#[cfg(not(all(target_os = "linux", not(madsim))))]
fn main() {
    eprintln!("cladefs-vm-crash runs on Linux outside madsim only");
    std::process::exit(2);
}
