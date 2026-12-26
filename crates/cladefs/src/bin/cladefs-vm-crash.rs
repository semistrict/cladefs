// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Kills real VMs in the midst of their writes, inside Falsim (tools/rewind, suite `vm_crash`):
//! cladefs's Firecracker on a node with nested KVM, booting cladefs's guest kernel, whose
//! `virtio_extent` driver serves XFS with `dax=always` from a disk cell's DAX window.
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
    /// `STEP`: a step is durable.
    pub const DURABLE: &str = "VM DURABLE ";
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
    use std::io::Write;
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
        let [source, target, kind, options] =
            [source, target, kind, options].map(|text| CString::new(text).expect("no NUL"));
        // SAFETY: NUL-terminated strings, alive for the call.
        let ret = unsafe {
            libc::mount(source.as_ptr(), target.as_ptr(), kind.as_ptr(), 0, options.as_ptr().cast())
        };
        ensure!(ret == 0, last_error(&format!("mount({target:?})")));
        Ok(())
    }

    fn given() -> Result<Given> {
        let line = std::fs::read_to_string("/proc/cmdline")?;
        let value = |name: &str| -> Result<u64> {
            let found = line.split_whitespace().find_map(|word| word.strip_prefix(name));
            found.with_context(|| format!("no {name} in {line:?}"))?.parse().context(line.clone())
        };
        Ok(Given {
            format: value("vm_crash.format=")?,
            seed: value("vm_crash.seed=")?,
            durable: value("vm_crash.durable=")?,
            steps: value("vm_crash.steps=")?,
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
        let made = std::process::Command::new("/bin/mkfs.xfs")
            // XFS is not supported under 300 MB, which matters to no check here, and a small disk
            // makes a branch short.
            .args(["--unsupported", "-q", "-K", "-f", "-b", "size=4096", DEVICE])
            .status()
            .context("running mkfs.xfs")?;
        ensure!(made.success(), "mkfs.xfs: {made}");
        mount(DEVICE, MOUNT, "xfs", "dax=always")?;
        for file in 0..FILES {
            let made = File::create(path(file))?;
            made.write_all_at(&vec![0; PAGES as usize * PAGE], 0)?;
            made.sync_all()?;
        }
        sync_directory()
    }

    /// Checks every file against the steps the host heard of, allowing for the one that may have
    /// been under way after them.
    fn check(given: &Given) -> Result<()> {
        let last = model::last_steps(given.seed, given.durable);
        let next = given.durable + 1;
        let Step { file: at, first, pages, how } = model::step(given.seed, next);
        let mut reached = Vec::new();
        for file in 0..FILES {
            let held = std::fs::read(path(file)).with_context(|| format!("reading file {file}"))?;
            ensure!(held.len() == PAGES as usize * PAGE, "file {file} is {} bytes", held.len());
            for (page, got) in (0..PAGES).zip(held.chunks_exact(PAGE)) {
                let number = last[file as usize][page as usize];
                let maybe = file == at && (first..first + pages).contains(&page);
                let found =
                    model::check(got, given.seed, number, maybe.then_some(next), file, page)
                        .map_err(anyhow::Error::msg)?;
                if maybe {
                    reached.push(found);
                }
            }
        }
        let all = |found| reached.iter().all(|is| *is == found);
        let (none, whole) = (all(Found::Before), all(Found::After));
        ensure!(
            how != How::Replace || none || whole,
            "step {next} replaced a part of file {at}: {reached:?}"
        );
        if given.durable > 0 {
            let how = match how {
                How::Write => "write",
                How::Map => "map",
                How::Replace => "replace",
            };
            let was = if none {
                "lost"
            } else if whole {
                "whole"
            } else {
                "partial"
            };
            say(&format!("{}vm_crash_{how}_in_flight_{was}", says::PROBE))?;
        }
        Ok(())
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
                    ensure!(libc::msync(mapped, len, libc::MS_SYNC) == 0, last_error("msync"));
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
        wait_for_disk()?;
        if given.format == 1 {
            format()?;
        } else {
            say(says::MOUNTING)?;
            mount(DEVICE, MOUNT, "xfs", "dax=always")?;
        }
        check(&given)?;
        say(says::CHECKED)?;
        // The step under way when the last VM died comes first: taken anew, it is whole.
        for number in given.durable + 1..=given.durable + given.steps {
            take(given.seed, number).with_context(|| format!("step {number}"))?;
            say(&format!("{}{number}", says::DURABLE))?;
        }
        say(says::IDLE)?;
        if given.steps == 0 {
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
        // A console that can't be written to has no reader to tell.
        let _ = say(&format!("{}{error:#}", says::FAILED));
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
    }

    impl Args {
        pub fn parse(given: &[String]) -> Result<Self> {
            let [control, vms, vm_dir, work, options @ ..] = given else {
                bail!(
                    "usage: cladefs-vm-crash host CONTROL_SOCK VM_SOCK VM_DIR WORK_DIR \
                     [--rounds N] [--steps N]"
                );
            };
            let [control, vms, vm_dir, work] = [control, vms, vm_dir, work].map(PathBuf::from);
            let mut args = Self { control, vms, vm_dir, work, rounds: 3, steps: 24 };
            for option in options.chunks(2) {
                match option {
                    [name, value] if name == "--rounds" => args.rounds = value.parse()?,
                    [name, value] if name == "--steps" => args.steps = value.parse()?,
                    other => bail!("unexpected {other:?}"),
                }
            }
            ensure!(args.rounds > 0 && args.steps > 0, "a round and a step at least");
            Ok(args)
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

    async fn boot(
        args: &Args,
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
        let backend = args.work.join("memory.sock");
        let vsock = args.work.join("vsock");
        let stream = args.work.join(format!("vsock_{STREAM_PORT}"));
        for stale in [&backend, &vsock, &stream] {
            match std::fs::remove_file(stale) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error).with_context(|| format!("removing {}", stale.display()));
                }
                _ => {}
            }
        }
        client
            .serve_memory(proto::ServeMemoryRequest {
                tenant: memory.tenant,
                cell: memory.id,
                socket: path(&backend)?,
                persist_deadline_ms: 60_000,
                connect_deadline_ms: 60_000,
                ..Default::default()
            })
            .await
            .context("serving the VM's memory")?;
        // `reboot=t`, a triple fault: the vCPU leaves KVM, and its thread ends the VM. The i8042's
        // reset (`reboot=k`) leaves that to another of Firecracker's threads, while the guest falls
        // through to real mode and spins there, so that Falsim's clock stops (see `vcpu_count`).
        let config = serde_json::json!({
            "boot-source": {
                "kernel_image_path": args.vm_dir.join("vmlinux"),
                "initrd_path": args.vm_dir.join("initrd"),
                "boot_args": format!(
                    "console=ttyS0 loglevel=4 reboot=t panic=-1 8250.nr_uarts=1 i8042.noaux \
                     i8042.nomux i8042.dumbkbd softlockup_panic=1 rdinit=/init {line}"
                ),
            },
            // One vCPU: Falsim's clock moves when its node leaves for the host, which a vCPU spinning
            // for another (to come up, to answer an IPI) never does, and the node hangs for good.
            "machine-config": { "vcpu_count": 1, "mem_size_mib": MEMORY_BYTES >> 20 },
            "drives": [],
            "memory-backend": { "backend_type": "Mappings", "backend_path": backend },
            "vsock": { "guest_cid": 3, "uds_path": vsock },
            "pmem": [{ "id": "disk", "size_mib": DISK_BYTES >> 20 }],
            "cladefs": [{
                "id": "disk",
                "tag": "disk",
                "path_on_host": disk.to_string(),
                "capacity": DISK_BYTES,
                "cladefsd_socket": args.vms,
                "disk": true,
                "stream": { "port": STREAM_PORT, "listener": stream },
            }],
        });
        let config_path = args.work.join("vm.json");
        std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;
        let log = args.work.join("firecracker.log");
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

    /// Follows a round's VM until it is killed, or ends of itself where `kill` is none: the steps
    /// it said are durable, `durable` before it.
    fn follow(vm: &mut Vm, durable: u64, kill: Option<KillAt>) -> Result<u64> {
        let mut heard = durable;
        let mut checked = false;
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
            } else if let Some(probe) = said.strip_prefix(says::PROBE) {
                buggify::probe(probe);
            } else if let Some(number) = said.strip_prefix(says::DURABLE) {
                let number: u64 = number.parse().with_context(|| line.clone())?;
                ensure!(number == heard + 1, "step {number} said durable after step {heard}");
                heard = number;
            } else if said == says::CHECKED {
                checked = true;
                if durable > 0 {
                    // explore.py wants it reached: a run without it checked empty disks alone.
                    buggify::probe("vm_crash_steps_checked");
                }
            } else if !said.starts_with("VM ") {
                println!("console: {line}");
            }
            if killed {
                // What it had said by then; the console ends with it.
                continue;
            }
            match kill {
                Some(KillAt::Mounting(after)) if said == says::MOUNTING => {
                    kill_after(vm, after)?;
                    killed = true;
                    buggify::probe("vm_crash_killed_mounting");
                }
                Some(KillAt::Step(step, after)) if heard >= durable + step => {
                    kill_after(vm, after)?;
                    killed = true;
                    buggify::probe("vm_crash_killed_writing");
                }
                _ => {}
            }
        }
        if kill.is_some() {
            if !killed {
                of_itself = Some(vm.process.wait()?);
            }
            if let Some(ended) = of_itself {
                bail!("the VM ended before it was killed: {ended}");
            }
        } else {
            let ended = vm.process.wait()?;
            ensure!(checked, "the VM ended without a check: {ended}");
            // It exits with an error after the guest's triple fault (`reboot=t`), but it exits.
            ensure!(ended.code().is_some(), "Firecracker died: {ended}");
        }
        Ok(heard)
    }

    pub fn run(args: &Args) -> Result<()> {
        let began = Instant::now();
        // For the calls to the daemon alone: following a VM's console blocks this thread.
        let calls = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let mut client =
            calls.block_on(control::connect(&args.control)).context("connecting to cladefsd")?;
        let made = calls
            .block_on(client.create_cell(proto::CreateCellRequest {
                capacity: DISK_BYTES,
                kind: proto::CellKind::Disk.into(),
                ..Default::default()
            }))
            .context("creating the disk cell")?
            .into_inner();
        let disk = cladefs::CellId { tenant: made.tenant, id: made.cell };
        let line = "vm_crash.format=1 vm_crash.seed=0 vm_crash.durable=0 vm_crash.steps=0";
        let mut vm = calls.block_on(boot(args, &mut client, disk, line))?;
        follow(&mut vm, 0, None).context("formatting the disk")?;
        drop(vm);
        println!("formatted at {:?}", began.elapsed());
        buggify::setup_complete();
        let seed = buggify::below(u64::MAX);
        if seed != 0 {
            // explore.py wants it reached: without it, every branch took the same steps.
            buggify::probe("vm_crash_seed_drawn");
        }
        let mut durable = 0;
        for round in 1..=args.rounds + 1 {
            let last = round > args.rounds;
            let kill = (!last).then(|| KillAt::draw(args.steps));
            let steps = if last { 0 } else { args.steps };
            println!(
                "round {round} at {:?}, seed {seed}: {durable} steps durable, {kill:?}",
                began.elapsed()
            );
            let line = format!(
                "vm_crash.format=0 vm_crash.seed={seed} vm_crash.durable={durable} \
                 vm_crash.steps={steps}"
            );
            let mut vm = calls.block_on(boot(args, &mut client, disk, &line))?;
            durable = follow(&mut vm, durable, kill)
                .with_context(|| format!("round {round}, seed {seed}, {durable} steps durable"))?;
            drop(vm);
            println!("round {round} done at {:?}: {durable} steps durable", began.elapsed());
        }
        println!("VM_CRASH_OK steps={durable} rounds={} in {:?}", args.rounds, began.elapsed());
        buggify::probe("vm_crash_done");
        Ok(())
    }
}

#[cfg(all(target_os = "linux", not(madsim)))]
fn main() {
    if std::process::id() == 1 {
        guest::main();
    }
    let given: Vec<String> = std::env::args().skip(1).collect();
    let run = || -> anyhow::Result<()> {
        anyhow::ensure!(given.first().is_some_and(|role| role == "host"), "its role is host");
        host::run(&host::Args::parse(&given[1..])?)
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
