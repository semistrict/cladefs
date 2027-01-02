// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Board 15000: the daemon through a moment of a host's trouble, and after it. A host's descriptors
//! run out for a while, its disk fills and is freed, its bucket's link drops for a minute: the
//! daemon's system calls fail as such a host's do while a fault window lasts
//! (`fault_injection::syscalls`), and its bucket's requests go through a proxy that fails them
//! (`bucket_cell::fault_proxy`), the daemon serving VM processes and their guests meanwhile, as
//! the test plays them. Once a fault window ends, every path, a VM process connecting and opening a cell,
//! a cell open throughout writing and committing, its guest's stream connecting again, works again
//! within [`HEALED_WITHIN`], with no restart, and every commit the daemon acknowledged reads back.
//! What failed meanwhile failed as the trouble says: a disk full's `ENOSPC`, never `EIO`.
//!
//! The test's own threads, which play the VM processes and their guests, are exempt: the fault windows
//! fail the daemon's calls alone.

use super::f_disk::{Disk, How, SLOT, SLOTS, page_of};
use super::stream::{Failure, RESPONSE, TOKEN, ask, bytes, guest_at_within, io};
use super::{BLOCK, Poll, eventually, host, pattern, read, write};
use crate::client::CellClient;
use bucket_cell::fault_proxy::{FaultProxy, Mode};
use cladefs_core::extent_requests::protocol as doc4;
use cladefs_core::{CellId, Errno, ExtentId};
use fault_injection::syscalls::{Failed, Injector, Rule, Threads};
use std::collections::BTreeMap;
use std::os::fd::AsFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a path may take to work again once a fault window ends: the daemon tries a failed accept
/// again after 50 ms (`server::ACCEPT_AGAIN`), with room for a loaded host.
const HEALED_WITHIN: Duration = Duration::from_secs(10);

/// How long a call of the test's waits for the daemon before it is taken for hung.
const ANSWERED_WITHIN: Duration = Duration::from_secs(20);

/// The threads a fault window fails the calls of: the daemon's, not the client threads of the VM
/// processes the test plays (`cladefs_wire::client`'s), nor the test's own, exempt.
fn the_daemons() -> Threads {
    Threads::Except(vec!["cladefsd client".into()])
}

/// The paths of the daemon's a run exercises, beside a VM process opening a cell and a cell open
/// throughout committing.
#[derive(Clone, Copy, Debug)]
struct Paths {
    /// A guest's streams, connecting again once lost as its driver does.
    streams: bool,
}

/// A daemon serving VM processes on its socket, one of them with a cell open throughout, whose
/// guest's streams come to the listener it handed the daemon, and another whose guest only
/// connects, its cell committing nothing: as the test plays them.
struct Rig {
    injector: Arc<Injector>,
    dir: tempfile::TempDir,
    /// The daemon's VM socket.
    socket: PathBuf,
    /// The cell open throughout.
    cell: Arc<CellClient>,
    /// Where its guest's streams connect.
    port: PathBuf,
    /// The other VM process's cell, which commits nothing, and where its guest's streams connect:
    /// what a guest connecting meets of the daemon's streams, whatever the cells' commits meet.
    idle: (Arc<CellClient>, PathBuf),
    /// The next sequence the cell's writes, its VM process's or its guest's, take.
    next: u64,
    /// Each extent its VM process and its guest were told committed, and its bytes.
    told: BTreeMap<ExtentId, Vec<u8>>,
    /// How many cells VM processes opened, each in a directory of its own.
    opened: u64,
}

impl Rig {
    /// Filters this test's calls with `rules`' (its injector), before the daemon starts any thread
    /// of its own, then starts it.
    fn new(rules: &[&Rule], seed: u64) -> Self {
        let injector = Injector::install(rules.iter().copied(), seed);
        injector.exempt();
        host();
        Self::start(injector)
    }

    fn start(injector: Arc<Injector>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("cladefsd.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || crate::server::serve(listener));
        let (cell, port) = vm(&socket, dir.path(), "cell");
        let idle = vm(&socket, dir.path(), "idle");
        let told = BTreeMap::new();
        let rig = Self { injector, dir, socket, cell, port, idle, next: 1, told, opened: 0 };
        rig.all_filtered();
        rig
    }

    /// Checks that no thread of the daemon's escaped the filter, whose calls no fault window would fail.
    fn all_filtered(&self) {
        let daemons = |name: &String| name.starts_with("cladefs");
        let unfiltered: Vec<String> = Injector::unfiltered().into_iter().filter(daemons).collect();
        assert_eq!(
            unfiltered,
            Vec::<String>::new(),
            "threads of the daemon's no fault window fails"
        );
    }

    /// The next extent of the cell open throughout.
    fn extent(&mut self) -> ExtentId {
        let extent = ExtentId { cell: self.cell.cell(), sequence: self.next };
        self.next += 1;
        extent
    }

    /// The cell open throughout writes an extent of its own and commits it, as its VM process
    /// does: told, if acknowledged.
    fn commit(&mut self) -> Result<(), Failure> {
        let extent = self.extent();
        let data = pattern(extent.sequence as u8, 2 * BLOCK);
        write(&self.cell, extent, 0, &data)?;
        self.cell.commit(None)?;
        self.told.insert(extent, data);
        Ok(())
    }

    /// Its guest writes an extent of its own on a stream connected anew and commits it in one
    /// request, as its driver does: told, if acknowledged.
    fn guest_commit(&mut self) -> Result<(), Failure> {
        self.guest_commit_within(ANSWERED_WITHIN)
    }

    fn guest_commit_within(&mut self, timeout: Duration) -> Result<(), Failure> {
        let extent = self.extent();
        let data = pattern(0x80 | extent.sequence as u8, BLOCK);
        let mut stream = guest_at_within(&self.port, timeout)?;
        let args = io(extent.cell, extent.sequence, 0, data.len());
        let flags = doc4::VIRTIO_EXTENT_WRITE_COMMIT | doc4::VIRTIO_EXTENT_WRITE_UPLOADED;
        let committed = bytes(doc4::VIRTIO_EXTENT_T_WRITE, flags, Some(args), &data);
        ask(&mut stream, &committed, RESPONSE)?;
        self.told.insert(extent, data);
        Ok(())
    }

    /// A stream of the other VM process's guest, connected anew and served.
    fn idle_guest(&mut self) -> Result<(), Failure> {
        guest_at(&self.idle.1).map(drop)
    }

    fn idle_guest_within(&mut self, timeout: Duration) -> Result<(), Failure> {
        guest_at_within(&self.idle.1, timeout).map(drop)
    }

    /// A VM process connects to the daemon, opens a cell of its own anew, writes an extent of it
    /// and commits it, and reads it back as written.
    fn open(&mut self) -> Result<(), Failure> {
        self.opened += 1;
        let dir = self.dir.path().join(format!("opened-{}", self.opened));
        let cell = CellClient::connect(&self.socket, &dir, 16 << 20)?;
        let extent = ExtentId { cell: cell.cell(), sequence: 1 };
        let data = pattern(0x40, BLOCK);
        write(&cell, extent, 0, &data)?;
        cell.commit(None)?;
        let back = read(&cell, extent, 0, data.len())?;
        assert!(back == data, "a VM process's own cell read back otherwise");
        Ok(())
    }

    /// Every extent the cell's VM process and its guest were told committed reads back as written.
    fn told_reads_back(&self) {
        for (extent, data) in &self.told {
            let back = read(&self.cell, *extent, 0, data.len());
            let len = back.as_ref().map(Vec::len);
            assert!(back.as_ref() == Ok(data), "{extent:?}, told committed, read back {len:?}");
        }
    }

    /// Each path works again within [`HEALED_WITHIN`] of its first try after the fault window's end,
    /// which failed `failed`: panics naming every path that doesn't, and how it failed.
    fn healed(&mut self, paths: Paths, failed: &Failed) {
        type Tried<'a> = (&'a str, fn(&mut Rig) -> Result<(), Failure>);
        let mut tried: Vec<Tried> = vec![
            ("a VM process opening a cell", Rig::open),
            ("the cell open throughout committing", Rig::commit),
        ];
        if paths.streams {
            tried.push(("a guest's stream connecting again", Rig::idle_guest));
            tried.push(("its guest committing on its stream", Rig::guest_commit));
        }
        let mut broken = Vec::new();
        for (what, path) in tried {
            let deadline = Instant::now() + HEALED_WITHIN;
            let mut last = path(self);
            while last.is_err() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                last = path(self);
            }
            if let Err(failure) = last {
                broken.push(format!("{what}: {failure:?}"));
            }
        }
        assert!(
            broken.is_empty(),
            "works not again within {HEALED_WITHIN:?} once the window, which failed {failed:?}, \
             ended:\n{}",
            broken.join("\n")
        );
        self.told_reads_back();
    }
}

/// A VM process connected to the daemon at `socket`, its cell `name` made below `dir`, and where
/// its guest's streams connect, the listener it handed the daemon.
fn vm(socket: &std::path::Path, dir: &std::path::Path, name: &str) -> (Arc<CellClient>, PathBuf) {
    let cell = Arc::new(CellClient::connect(socket, dir.join(name), 64 << 20).unwrap());
    let port = dir.join(format!("{name}.vsock_5000"));
    let bound = UnixListener::bind(&port).unwrap();
    cell.guest_stream(false, false, TOKEN, None, false, false, bound.as_fd()).unwrap();
    // The daemon holds its own: the VM process's closes, as a VMM's does once handed over.
    drop(bound);
    (cell, port)
}

/// A guest's stream, connected to `port` anew as its driver connects once its stream is lost,
/// its token sent, and served: its `INFO` answered.
fn guest_at(port: &std::path::Path) -> Result<UnixStream, Failure> {
    guest_at_within(port, ANSWERED_WITHIN)
}

/// Waits for `done`, failing after [`HEALED_WITHIN`] with what `window` failed and what
/// `injector` was asked about.
fn until(
    what: &str,
    window: &fault_injection::syscalls::FaultWindow,
    injector: &Injector,
    done: impl Fn() -> bool,
) {
    assert!(
        eventually(HEALED_WITHIN, Poll::Sleep(10), done),
        "{what}: not within {HEALED_WITHIN:?} (failed {:?}, asked {:?})",
        window.failed(),
        injector.asked()
    );
}

/// Runs `work` on a thread of the test's, exempt, as a VM process's or a guest's: what it
/// returned, or, if it took longer than `timeout`, that it hung.
fn exempt_within<T: Send + 'static>(
    injector: &Arc<Injector>,
    timeout: Duration,
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    let injector = injector.clone();
    let worked = super::within(timeout, move || {
        injector.exempt();
        work()
    });
    worked.unwrap_or_else(|_| Err(Failure::Other(format!("no answer within {timeout:?}"))))
}

/// Board 15000, board 14983: fault windows of descriptors run out, `EMFILE`, `ENFILE`, `ENOBUFS` and
/// `ENOMEM` on every call that makes one, each fault window a random part of those calls, failing each
/// as often as the seed says, while the daemon's VM processes open cells, a cell open throughout
/// writes and commits, and, as `paths` says, its guest's streams connect again: after each, every
/// path works again.
fn descriptors_run_out_and_free_again(paths: Paths) {
    let seed = fault_injection::seed();
    let mut rng = fault_injection::Rng::new(seed);
    let all = Rule::descriptors().threads(the_daemons());
    let mut rig = Rig::new(&[&all], seed);
    rig.commit().unwrap();
    rig.open().unwrap();
    if paths.streams {
        rig.guest_commit().unwrap();
    }
    let mut fired = 0;
    for round in 0..8 {
        let odds = *rng.pick(&[0.3, 0.7, 1.0]);
        let mut keep = fault_injection::Rng::new(rng.next());
        let rule = all.clone().odds(odds).only(|_| keep.chance(0.75));
        let lasts = Duration::from_millis(rng.below(50..400));
        let calls: Vec<libc::c_long> = rule.calls.iter().map(|(call, _)| call.nr).collect();
        eprintln!("round {round}: calls {calls:?} failing at odds {odds} for {lasts:?}");
        let window = rig.injector.fault(rule);
        let began = Instant::now();
        // Bound each probe during the fault window so `accept4` retries at `odds = 1.0` do not
        // stall the thread that owns `window.end()` for 3 * ANSWERED_WITHIN (60s) per round
        // (board 15394). `rig.healed` still enforces full `HEALED_WITHIN` / `ANSWERED_WITHIN`.
        let probe_wait = lasts.max(Duration::from_millis(250));
        // Meanwhile, each path tried, as a host's VM processes and guests go on.
        let mut meanwhile = Vec::new();
        while began.elapsed() < lasts {
            rig.opened += 1;
            let (socket, dir) =
                (rig.socket.clone(), rig.dir.path().join(format!("m-{}", rig.opened)));
            let opening = exempt_within(&rig.injector, probe_wait, move || {
                Ok(CellClient::connect(&socket, &dir, 16 << 20).map(drop)?)
            });
            meanwhile.push(("opening", opening));
            meanwhile.push(("committing", rig.commit()));
            if paths.streams {
                meanwhile.push(("a guest connecting", rig.idle_guest_within(probe_wait)));
                meanwhile.push(("its guest", rig.guest_commit_within(probe_wait)));
            }
        }
        let failed = window.end();
        let failures: Vec<_> = meanwhile.iter().filter(|(_, result)| result.is_err()).collect();
        eprintln!(
            "round {round}: the fault window failed {failed:?}; meanwhile, failing: {failures:?}"
        );
        fired += failed.total();
        rig.healed(paths, &failed);
    }
    assert!(
        fired > 0,
        "no fault window failed a call of the daemon's; asked {:?}",
        rig.injector.asked()
    );
}

/// Board 15000, board 15015: descriptors run out for a while, and free: a VM process opens a cell
/// again, and a cell open throughout commits again, at once.
#[test]
fn cells_work_again_once_descriptors_free() {
    descriptors_run_out_and_free_again(Paths { streams: false });
}

/// Board 15000, boards 14983, 15015: descriptors run out for a while, and free: every path works
/// again at once, its guest's streams connecting again among them.
#[test]
fn every_path_works_again_once_descriptors_free() {
    descriptors_run_out_and_free_again(Paths { streams: true });
}

/// Board 15000, board 14868: a disk failing for a while as `failing` says, its writes under the
/// daemon's directories failing as often as the seed says, while the cell open throughout writes
/// and commits, its guest commits on its stream, and VM processes open cells: what fails, fails
/// with one of `errors` alone. Then every path works again.
fn disk_fails_for_a_while(failing: Rule, errors: &[Errno]) {
    let seed = fault_injection::seed();
    let mut rng = fault_injection::Rng::new(seed);
    let rule = failing.threads(the_daemons());
    let mut rig = Rig::new(&[&rule], seed);
    // The daemon's directories, its cells' and its caches', are all below the test's.
    let under = rig.dir.path().to_owned();
    rig.commit().unwrap();
    rig.guest_commit().unwrap();
    let writes: Vec<libc::c_long> =
        fault_injection::syscalls::write_calls().into_iter().map(|call| call.nr).collect();
    let mut fired = 0;
    let mut write_fired = 0;
    for round in 0..6 {
        let odds = *rng.pick(&[0.3, 1.0]);
        let lasts = Duration::from_millis(rng.below(100..600));
        eprintln!("round {round}: {errors:?} at odds {odds} for {lasts:?}");
        let window = rig.injector.fault(rule.clone().odds(odds).under(&under));
        let began = Instant::now();
        let mut meanwhile: Vec<(&str, Result<(), Failure>)> = Vec::new();
        while began.elapsed() < lasts {
            meanwhile.push(("committing", rig.commit()));
            meanwhile.push(("its guest", rig.guest_commit()));
            meanwhile.push(("opening", rig.open()));
        }
        let failed = window.end();
        let failures: Vec<_> = meanwhile.iter().filter(|(_, result)| result.is_err()).collect();
        eprintln!(
            "round {round}: the fault window failed {failed:?}; meanwhile, failing: {failures:?}"
        );
        for (what, result) in &meanwhile {
            if let Err(failure) = result {
                let as_the_disk =
                    matches!(failure, Failure::Errno(errno) if errors.contains(errno));
                assert!(
                    as_the_disk,
                    "{what} failed otherwise than the disk did, {errors:?}: {failure:?}"
                );
            }
        }
        fired += failed.total();
        write_fired += writes.iter().map(|&nr| failed.of(nr)).sum::<u64>();
        rig.healed(Paths { streams: true }, &failed);
    }
    assert!(
        fired > 0 && write_fired > 0,
        "no fault window failed a write of the daemon's under {} (fired {fired}, writes \
         {write_fired}); asked {:?}",
        under.display(),
        rig.injector.asked()
    );
}

/// Board 15000, board 14868, boards 15015, 15016: a disk full for a while fails what it fails
/// with `ENOSPC`, never `EIO`, and every path works again once it has room.
#[test]
fn a_disk_full_for_a_while_fails_enospc_and_works_again() {
    disk_fails_for_a_while(Rule::no_space(), &[Errno::ENOSPC]);
}

/// Board 15000, board 15015 (hotbed question 666): a disk failing for a while (`EIO`) fails what
/// it fails with `EIO`, and every path works again once it answers.
#[test]
fn a_disk_failing_for_a_while_fails_eio_and_works_again() {
    disk_fails_for_a_while(Rule::failing_disk(), &[Errno::EIO]);
}

impl Rig {
    fn disk(&self) -> (tempfile::TempDir, Disk) {
        Self::disk_in(super::isolated_test_dir())
    }

    /// A disk whose directory's allotment is registered before its cell opens, so that the
    /// cell's `HostDir` charges it (board 17452). Bind all three: the allotment outlives the cell.
    fn allotted_disk(&self) -> (tempfile::TempDir, Arc<local_cell::footprint::Allotment>, Disk) {
        let dir = super::isolated_test_dir();
        let allotment = local_cell::footprint::allotment(dir.path()).unwrap();
        let (dir, disk) = Self::disk_in(dir);
        (dir, allotment, disk)
    }

    fn disk_in(dir: tempfile::TempDir) -> (tempfile::TempDir, Disk) {
        let mut disk = Disk::new(dir.path(), 64 << 20);
        disk.write(0, 1);
        disk.uploaded().unwrap();
        (dir, disk)
    }

    /// Board 17396. Keep the VM and its attachment alive across the fault. Distinct
    /// slots ensure a later successful write cannot repair an earlier lost one.
    fn disk_window(rule: Rule, error: Option<Errno>) {
        let rig = Self::new(&[&rule], fault_injection::seed());
        let (_dir, mut disk) = rig.disk();
        // Five slots exceed the 32 MiB queue. The worker has to stage a prefix
        // before it can take the last chunk, even when it coalesces aggressively.
        for slot in 1..7 {
            disk.write(slot, slot as u64 + 1);
        }
        disk.ordered(1).unwrap();
        let window = rig.injector.fault(rule.threads(the_daemons()).under(&disk.path));
        let injector = rig.injector.clone();
        let committing = std::thread::spawn(move || {
            injector.exempt();
            let ordered = disk.ordered_slots(2..7);
            let barrier = disk.uploaded();
            (disk, ordered, barrier)
        });
        until("F_DISK write", &window, &rig.injector, || window.failed().total() > 0);
        std::thread::sleep(Duration::from_millis(200));
        let answered = committing.is_finished();
        let failed = window.end();
        let (mut disk, ordered, barrier) =
            super::within(ANSWERED_WITHIN, move || committing.join().unwrap())
                .expect("F_DISK did not resume");
        eprintln!("F_DISK {failed:?}, ordered {ordered:?}, barrier {barrier:?}");
        // An implementation may hold the request until space returns. If it
        // answered during the window it must have reported the original errno.
        if answered {
            assert_eq!(barrier, Err(Failure::Errno(error.expect("barrier passed a stalled disk"))));
        }
        for result in [&ordered, &barrier] {
            if let Err(failure) = result {
                assert_eq!(Some(failure), error.map(Failure::Errno).as_ref());
            }
        }
        // What the recovery was at, for a failure to say where the time went.
        let at = Arc::new(Mutex::new(""));
        let step = {
            let at = at.clone();
            move |doing| *at.lock().unwrap() = doing
        };
        let began = Instant::now();
        exempt_within(&rig.injector, HEALED_WITHIN, move || {
            step("committing anew");
            disk.write(7, 8);
            disk.ordered(7)?;
            step("reading on the same attachment");
            disk.check(0, 1);
            disk.check(1, 2);
            // Detach only after proving recovery on the original attachment.
            step("attaching anew");
            let mut disk = disk.cold();
            step("reading the committed image");
            disk.check(0, 1);
            disk.check(1, 2);
            if ordered.is_ok() || barrier.is_ok() {
                for slot in 2..7 {
                    disk.check(slot, slot as u64 + 1);
                }
            }
            disk.check(7, 8);
            step("uploading");
            disk.uploaded()?;
            step("detaching");
            disk.finish();
            Ok(())
        })
        .unwrap_or_else(|failure| {
            panic!("F_DISK not recovered, {}: {failure:?}", at.lock().unwrap())
        });
        eprintln!("F_DISK recovered within {:?}", began.elapsed());
    }
}

/// Board 19855: a VM goes, however it `goes`, as its disk refuses `Ordered` commits it was answered
/// for. What its cell doesn't have is dropped, as in a crash, without waiting for the disk to work,
/// so that the cell closes, or says it can't for now, for the commits it has. Who opens it next, once
/// the disk works, reads a state the guest committed, no older than its last upload.
fn f_disk_in_trouble_as_its_vm_goes(rule: Rule, trouble: Errno, goes: fn(Disk) -> OpensNext) {
    let rig = Rig::new(&[&rule], fault_injection::seed());
    // A write failing at some odds fails a batch in the middle.
    for odds in [1.0, 0.5] {
        let (_dir, mut disk) = rig.disk();
        let next = super::isolated_test_dir();
        disk.write(1, 2);
        disk.write(2, 3);
        disk.uploaded().unwrap();
        disk.write(1, 12);
        disk.write(2, 13);
        let path = disk.path.clone();
        let rule = rule.clone().threads(the_daemons()).under(&path).odds(odds);
        let window = rig.injector.fault(rule);
        // Both answered within the blip, one of them queued behind the batch refused.
        disk.ordered(1).unwrap();
        disk.ordered(2).unwrap();
        until("F_DISK write", &window, &rig.injector, || window.failed().total() > 0);
        let injector = rig.injector.clone();
        let going = std::thread::spawn(move || {
            injector.exempt();
            goes(disk)
        });
        let (gone, closes) = closes_within(going, &path, trouble);
        let failed = window.end();
        eprintln!("odds {odds}: {failed:?}");
        assert!(closes, "a VM's disk not let go of until it works");
        let opens_next = super::within(ANSWERED_WITHIN, move || gone.join().unwrap())
            .expect("the cell never closed");
        exempt_within(&rig.injector, HEALED_WITHIN, move || {
            let disk = opens_next(next.path(), trouble);
            disk.check(0, 1);
            let has = [(1, 2), (2, 3)].map(|(slot, before)| {
                let is_new = disk.holds(slot, before + 10);
                if !is_new {
                    disk.check(slot, before);
                }
                is_new
            });
            eprintln!("odds {odds}: has the commits {has:?}");
            assert_ne!(has, [false, true], "a commit without the one before it");
            disk.finish();
            Ok(())
        })
        .unwrap();
    }
}

/// Whether the cell at `path` closes as its VM is `going`, or is closing and has whoever opens it
/// told of its disk's `trouble`: the queue in front of it is done with it then.
fn closes_within<T>(
    going: std::thread::JoinHandle<T>,
    path: &Path,
    trouble: Errno,
) -> (std::thread::JoinHandle<T>, bool) {
    let deadline = Instant::now() + ANSWERED_WITHIN;
    while Instant::now() < deadline {
        let path = path.to_owned();
        let told = || super::within(ANSWERED_WITHIN, move || super::f_disk::opening_fails(&path));
        if going.is_finished() || told() == Ok(Some(trouble)) {
            return (going, true);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    (going, false)
}

/// Opens the disk of a VM that went in the trouble given, by one in the directory given if need be.
type OpensNext = Box<dyn FnOnce(&Path, Errno) -> Disk + Send>;

fn its_cell_is_hung_up(disk: Disk) -> OpensNext {
    let hung_up = disk.hang_up();
    Box::new(|_, trouble| hung_up.attach_after(trouble))
}

fn the_vm_is_killed(disk: Disk) -> OpensNext {
    let path = disk.path.clone();
    disk.vanish();
    Box::new(|next, trouble| Disk::of_a_killed_vm(next, path, 64 << 20, trouble))
}

#[test]
fn f_disk_hung_up_as_its_disk_fails_is_let_go_of() {
    f_disk_in_trouble_as_its_vm_goes(Rule::failing_disk(), Errno::EIO, its_cell_is_hung_up);
}

#[test]
fn f_disk_hung_up_as_its_disk_is_full_is_let_go_of() {
    f_disk_in_trouble_as_its_vm_goes(Rule::no_space(), Errno::ENOSPC, its_cell_is_hung_up);
}

#[test]
fn f_disk_of_a_vm_killed_as_its_disk_fails_is_let_go_of() {
    f_disk_in_trouble_as_its_vm_goes(Rule::failing_disk(), Errno::EIO, the_vm_is_killed);
}

#[test]
fn f_disk_of_a_vm_killed_as_its_disk_is_full_is_let_go_of() {
    f_disk_in_trouble_as_its_vm_goes(Rule::no_space(), Errno::ENOSPC, the_vm_is_killed);
}

/// A VM hangs up two disks one after the other, as it shuts down, the first in trouble with commits
/// answered for, and the second's queued behind them: those of the first are dropped, and the
/// second, whose own disk works, is let go of meanwhile, with all of its own.
#[test]
fn f_disk_hung_up_behind_one_in_trouble_keeps_its_commits() {
    let rule = Rule::failing_disk();
    let rig = Rig::new(&[&rule], fault_injection::seed());
    let ((_dir, mut disk), beside_dir) = (rig.disk(), super::isolated_test_dir());
    let mut beside = disk.beside(beside_dir.path().join("image"));
    for slot in 0..2 {
        beside.write(slot, slot as u64 + 11);
    }
    beside.ordered(0).unwrap();
    disk.write(1, 2);
    disk.write(2, 3);
    let beside_path = beside.path.clone();
    let window = rig.injector.fault(rule.threads(the_daemons()).under(&disk.path));
    // The first's cell may take one, whose flush its disk refuses, and none after it: the next is
    // answered within the blip, and the other's, queued behind it.
    disk.ordered(1).unwrap();
    until("F_DISK write", &window, &rig.injector, || window.failed().total() > 0);
    disk.ordered(2).unwrap();
    beside.ordered(1).unwrap();
    // Its cell waits for its disk, with what it has.
    let injector = rig.injector.clone();
    let hanging_up = std::thread::spawn(move || {
        injector.exempt();
        disk.hang_up()
    });
    exempt_within(&rig.injector, ANSWERED_WITHIN, move || {
        beside.hang_up();
        Ok(())
    })
    .expect("a disk that works not let go of until another does");
    window.end();
    let hung_up = super::within(ANSWERED_WITHIN, move || hanging_up.join().unwrap())
        .expect("the first disk's cell never closed");
    exempt_within(&rig.injector, HEALED_WITHIN, move || {
        let disk = hung_up.attach_after(Errno::EIO);
        let beside = disk.beside(beside_path);
        disk.check(0, 1);
        for slot in 0..2 {
            beside.check(slot, slot as u64 + 11);
        }
        beside.hang_up();
        disk.finish();
        Ok(())
    })
    .unwrap();
}

#[test]
fn f_disk_recovers_after_enospc() {
    Rig::disk_window(Rule::no_space(), Some(Errno::ENOSPC));
}

#[test]
fn f_disk_recovers_after_eio() {
    Rig::disk_window(Rule::failing_disk(), Some(Errno::EIO));
}

#[test]
fn f_disk_waits_for_a_stalled_disk() {
    Rig::disk_window(Rule::stalled_disk(), None);
}

/// Board 17396: an F_DISK's bucket out of reach for a while, each of [`BUCKET_WINDOWS`]' ways,
/// as its guest commits a slot `Ordered` and then waits for it to be uploaded: the `Ordered` commit
/// is acknowledged at once, as it waits for no upload; the upload never is while the bucket fails,
/// though it may fail; once it is reached again, the upload is answered within
/// [`UPLOADED_WITHIN`], and one asked for then succeeds. Every slot acknowledged reads back, on the
/// same attachment and cold, from its committed image, once the disk is attached anew.
#[test]
fn f_disk_uploads_again_once_its_bucket_is_reached_again() {
    let bucket = Bucket::host();
    // No system call fails here: the rig wants an injector, and the bucket is what fails.
    let injector = Injector::install([&Rule::no_space()], fault_injection::seed());
    injector.exempt();
    let rig = Rig::start(injector);
    let (_dir, mut disk) = rig.disk();
    for (round, (mode, lasts)) in BUCKET_WINDOWS.into_iter().enumerate() {
        let slot = round + 1;
        eprintln!("round {round}: the F_DISK's bucket {mode:?} for {lasts:?}");
        bucket.proxy.set_mode(mode);
        disk.write(slot, slot as u64 + 1);
        disk.ordered(slot).unwrap();
        let uploading = std::thread::spawn(move || {
            let uploaded = disk.uploaded();
            (disk, uploaded)
        });
        std::thread::sleep(lasts);
        let answered_meanwhile = uploading.is_finished();
        bucket.proxy.set_mode(Mode::Serve);
        let uploaded;
        (disk, uploaded) = super::within(UPLOADED_WITHIN, move || uploading.join().unwrap())
            .unwrap_or_else(|_| panic!("an F_DISK upload unanswered after the bucket {mode:?}"));
        // It may fail while the bucket fails, saying so; never succeed.
        if answered_meanwhile {
            assert!(uploaded.is_err(), "an F_DISK upload acknowledged while the bucket {mode:?}");
        }
        if let Err(failure) = uploaded {
            // Failed, it said so: the next upload asked for takes the slot.
            eprintln!("round {round}: the upload asked for meanwhile failed {failure:?}");
        }
        disk = super::within(UPLOADED_WITHIN, move || {
            let uploaded = disk.uploaded();
            (disk, uploaded)
        })
        .map(|(disk, uploaded)| {
            assert_eq!(uploaded, Ok(()), "an F_DISK upload once the bucket mended, after {mode:?}");
            disk
        })
        .unwrap_or_else(|_| panic!("an F_DISK upload hung once the bucket mended, after {mode:?}"));
        for saved in 0..=slot {
            disk.check(saved, saved as u64 + 1);
        }
    }
    let disk = disk.cold();
    for slot in 0..=BUCKET_WINDOWS.len() {
        disk.check(slot, slot as u64 + 1);
    }
    let proxy = Arc::new(bucket.proxy);
    let _keep_proxy = proxy.clone();
    let disk = super::within(UPLOADED_WITHIN, move || {
        disk.into_version(|| {
            proxy.set_mode(Mode::Reset);
            let recovery = proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                recovery.set_mode(Mode::Serve);
            })
        })
    })
    .expect("version disk open hung after the bucket recovered");
    for slot in 0..=BUCKET_WINDOWS.len() {
        disk.check(slot, slot as u64 + 1);
    }
    disk.finish();
}

/// Waits until `cell`'s uploader reports `pred(status)` or panics after `within`.
fn wait_upload_status(
    cell: u64,
    within: Duration,
    pred: impl Fn(&local_cell::upload::UploadStatus) -> bool,
) -> local_cell::upload::UploadStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some((_, status)) = crate::cells::upload_statuses(crate::Daemon::process())
            .into_iter()
            .find(|(id, _)| id.id == cell)
            && pred(&status)
        {
            return status;
        }
        assert!(Instant::now() < deadline, "cell {cell}: upload status predicate timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Board 17452 / 17396 / 17329: when the host disk is under pressure while the bucket is failing
/// and un-uploaded local segments exist, an F_DISK `Ordered` commit must stall at the lag bound
/// until uploads free local disk space rather than acknowledging immediately or smashing into
/// `ENOSPC` and silently rolling back.
#[test]
fn f_disk_ordered_waits_under_disk_pressure_while_bucket_fails() {
    let bucket = Bucket::host();
    let injector = Injector::install([&Rule::no_space()], fault_injection::seed());
    injector.exempt();
    let rig = Rig::start(injector);
    let (_dir, allotment, mut disk) = rig.allotted_disk();
    let host_disk = allotment.disk().clone();
    let cell = disk.cell();

    bucket.proxy.set_mode(Mode::BlackHole);
    // Commit 4 slots (32 MiB) so un-uploaded local segments take enough space that freeing them
    // via upload creates headroom for the next 8 MiB slot commit under a tight pressure share.
    for slot in 1..5 {
        disk.write(slot, slot as u64 + 1);
    }
    disk.ordered_slots(1..5).unwrap();
    wait_upload_status(cell, ANSWERED_WITHIN, |s| s.pending_bytes > 0);

    let tight_share = allotment.charged().saturating_add(4 << 20);
    allotment.set_share(Some(tight_share));
    host_disk.govern(host_disk.allowance(), host_disk.headroom(), true);

    disk.write(5, 6);
    let committing = std::thread::spawn(move || {
        let res = disk.ordered(5);
        (disk, res)
    });
    // Must stall while bucket is black-holed and local disk is under pressure.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !committing.is_finished(),
        "F_DISK Ordered commit did not stall under host disk pressure while bucket failed"
    );
    let stalled = wait_upload_status(cell, Duration::from_secs(5), |s| s.stalls > 0);
    assert!(stalled.stalls > 0, "expected upload lag stall counter to increment");

    // Once the bucket recovers, uploads free slots 1..5 and slot 5 commits cleanly without ENOSPC.
    bucket.proxy.set_mode(Mode::Serve);
    let (mut disk, ordered) = super::within(UPLOADED_WITHIN, move || committing.join().unwrap())
        .expect("F_DISK Ordered commit hung after bucket recovered");
    allotment.set_share(None);
    host_disk.govern(u64::MAX, 0, false);
    assert_eq!(ordered, Ok(()), "F_DISK Ordered commit should succeed once uploads free space");

    disk.uploaded().unwrap();
    for slot in 0..=5 {
        disk.check(slot, slot as u64 + 1);
    }
    let disk = disk.cold();
    for slot in 0..=5 {
        disk.check(slot, slot as u64 + 1);
    }
    disk.finish();
}

/// Board 17396: when local disk allotment genuinely has no room (even with zero pending upload),
/// an F_DISK `Ordered` commit must fail synchronously with `ENOSPC` rather than acknowledging and
/// silently rolling back, and must keep the disk healthy once space returns.
#[test]
fn f_disk_enospc_fails_synchronously_without_silent_rollback() {
    let rule = Rule::no_space();
    let rig = Rig::new(&[&rule], fault_injection::seed());
    let (_dir, allotment, mut disk) = rig.allotted_disk();
    disk.write(1, 2);
    disk.ordered(1).unwrap();
    disk.uploaded().unwrap();

    let charged = allotment.charged();
    assert!(charged > 0, "expected disk cell to charge its allotment");
    // Cap strictly below a single 8 MiB slot so background trimming of already-uploaded segments
    // cannot open enough room for slot 2.
    allotment.set_limit(Some(1 << 20));

    disk.write(2, 3);
    let ordered = disk.ordered(2);
    allotment.set_limit(None);
    assert_eq!(
        ordered,
        Err(Failure::Errno(Errno::ENOSPC)),
        "tight-allotment F_DISK Ordered commit must fail synchronously with ENOSPC"
    );

    // The same attachment stays alive and commits cleanly once space returns; prior commits stay
    // intact both live and cold.
    disk.ordered(2).expect("F_DISK attachment must recover after synchronous ENOSPC");
    disk.uploaded().unwrap();
    for slot in 0..=2 {
        disk.check(slot, slot as u64 + 1);
    }
    let disk = disk.cold();
    for slot in 0..=2 {
        disk.check(slot, slot as u64 + 1);
    }
    disk.finish();
}

/// Board 15000, board 15015: a cell's disk full for a moment, as its commit appends its records:
/// the commit fails `ENOSPC`, and once the disk has room, the cell commits again.
#[test]
fn a_cell_commits_again_once_its_disk_has_room() {
    let rule = Rule::no_space().threads(the_daemons());
    let mut rig = Rig::new(&[&rule], fault_injection::seed());
    let window = rig.injector.fault(rule.under(rig.dir.path()));
    assert_eq!(rig.commit(), Err(Failure::Errno(Errno::ENOSPC)));
    let failed = window.end();
    assert_eq!(rig.commit(), Ok(()), "once the disk has room again; it failed {failed:?}");
    rig.told_reads_back();
}

/// Board 15000, board 15015: the daemon out of descriptors for a moment, as a cell commits (its
/// logs' opening and syncing failing `EMFILE`, `ENFILE`, `ENOMEM`): once it has them again, the cell
/// commits again.
#[test]
fn a_cell_commits_again_once_descriptors_free() {
    let rule = Rule::descriptors().threads(the_daemons());
    let mut rig = Rig::new(&[&rule], fault_injection::seed());
    let window = rig.injector.fault(rule);
    let meanwhile = rig.commit();
    let failed = window.end();
    eprintln!("the commit made meanwhile: {meanwhile:?}, the fault window failing {failed:?}");
    assert_eq!(rig.commit(), Ok(()), "once descriptors free; the fault window failed {failed:?}");
    rig.told_reads_back();
}

/// Board 15000, board 15016: a VM process opening a cell while the host's disk is full is told
/// so, `ENOSPC`, not `EIO`; and opens one once it has room.
#[test]
fn vm_processes_are_told_enospc_while_the_disk_is_full() {
    let rule = Rule::no_space().threads(the_daemons());
    let mut rig = Rig::new(&[&rule], fault_injection::seed());
    let window = rig.injector.fault(rule.under(rig.dir.path()));
    assert_eq!(rig.open(), Err(Failure::Errno(Errno::ENOSPC)));
    let failed = window.end();
    assert_eq!(rig.open(), Ok(()), "once the disk has room again; it failed {failed:?}");
}

/// Board 19668: a VM process goes while the host's disk is full, its last commit answered and not
/// yet local. Whoever opens its cell meanwhile is told `ENOSPC`, not the older state the disk
/// holds; and once the disk has room, the commit is there.
#[test]
fn a_cells_last_commit_outlives_a_disk_full_as_its_vm_goes() {
    let rule = Rule::no_space().threads(the_daemons());
    let rig = Rig::new(&[&rule], fault_injection::seed());
    let dir = rig.dir.path().join("going");
    let open = || CellClient::connect(&rig.socket, &dir, 16 << 20);
    let cell = open().unwrap();
    let extent = ExtentId { cell: cell.cell(), sequence: 1 };
    let data = pattern(0x40, BLOCK);
    write(&cell, extent, 0, &data).unwrap();
    let window = rig.injector.fault(rule.under(&dir));
    cell.commit_ordered(None).unwrap();
    drop(cell);
    assert_eq!(open().map(drop).map_err(|err| err.errno()), Err(Some(Errno::ENOSPC)));
    let failed = window.end();
    // Its close, trying again on its own time, may not have found the room yet.
    let deadline = Instant::now() + Duration::from_secs(10);
    let cell = loop {
        match open() {
            Err(err) if err.errno() == Some(Errno::ENOSPC) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            opened => break opened.unwrap(),
        }
    };
    let back = read(&cell, extent, 0, data.len());
    assert!(back.as_ref() == Ok(&data), "{:?}; it failed {failed:?}", back.map(|back| back.len()));
}

/// Board 14983: a VM's guest stream listener backs off and retries when `accept4` fails with
/// `EMFILE`/`ENFILE`/`ENOBUFS`/`ENOMEM`, counts the retries in `cladefsd_stream_accept_retries_total`,
/// serves the guest once the fault window ends, and still stops cleanly when the connection ends.
#[test]
fn streams_are_accepted_again_once_accept4_succeeds() {
    let accepts = Rule::descriptors()
        .threads(the_daemons())
        .only(|(call, _)| [libc::SYS_accept, libc::SYS_accept4].contains(&call.nr));
    let mut rig = Rig::new(&[&accepts], fault_injection::seed());
    let before =
        crate::Daemon::process().stream_accept_retries.load(std::sync::atomic::Ordering::Relaxed);
    let window = rig.injector.fault(accepts);
    let port = rig.port.clone();
    let injector = rig.injector.clone();
    let connecting = std::thread::spawn(move || {
        injector.exempt();
        guest_at(&port)
    });
    until("three stream accepts failed", &window, &rig.injector, || window.failed().total() >= 3);
    assert!(!connecting.is_finished(), "a guest stream served while accept4 failed");
    let failed = window.end();
    let served = super::within(HEALED_WITHIN, move || connecting.join().unwrap());
    assert!(matches!(served, Ok(Ok(_))), "{served:?}, the fault window failing {failed:?}");
    let after =
        crate::Daemon::process().stream_accept_retries.load(std::sync::atomic::Ordering::Relaxed);
    assert!(after >= before + 3, "expected stream_accept_retries >= {}, got {after}", before + 3);
    rig.healed(Paths { streams: true }, &failed);
}

/// Board 15000: the daemon's accepts of VM processes failing for a while as descriptors run out
/// (`accept4`, `EMFILE`...): a VM process connecting meanwhile waits, and is served once they free,
/// as the daemon tries an accept again (TASK-79.35).
#[test]
fn vm_processes_are_served_once_descriptors_free() {
    let accepts = Rule::descriptors()
        .threads(the_daemons())
        .only(|(call, _)| [libc::SYS_accept, libc::SYS_accept4].contains(&call.nr));
    let mut rig = Rig::new(&[&accepts], fault_injection::seed());
    let window = rig.injector.fault(accepts);
    let (socket, dir) = (rig.socket.clone(), rig.dir.path().join("connecting"));
    let injector = rig.injector.clone();
    let connecting = std::thread::spawn(move || {
        injector.exempt();
        CellClient::connect(&socket, &dir, 16 << 20).map(|cell| cell.cell()).map_err(Failure::from)
    });
    // Its connection waits in the listener's queue, its accepts failing, until the fault window ends.
    until("three accepts failed", &window, &rig.injector, || window.failed().total() >= 3);
    assert!(!connecting.is_finished(), "a VM process served while its accepts failed");
    let failed = window.end();
    let served = super::within(HEALED_WITHIN, move || connecting.join().unwrap());
    assert!(matches!(served, Ok(Ok(_))), "{served:?}, the fault window failing {failed:?}");
    rig.healed(Paths { streams: true }, &failed);
}

/// Board 15000: a disk that stops answering for a while, its writes and syncs under the daemon's
/// directories held unanswered: a commit made meanwhile waits, and is acknowledged once the disk
/// answers again; every path works again, and every commit acknowledged reads back.
#[test]
fn commits_wait_for_a_stalled_disk_and_are_acknowledged_once_it_answers() {
    let rule = Rule::stalled_disk().threads(the_daemons());
    let mut rig = Rig::new(&[&rule], fault_injection::seed());
    rig.commit().unwrap();
    let window = rig.injector.fault(rule.under(rig.dir.path()));
    let extent = rig.extent();
    let data = pattern(extent.sequence as u8, 2 * BLOCK);
    write(&rig.cell, extent, 0, &data).unwrap();
    let (committing, injector) = (rig.cell.clone(), rig.injector.clone());
    let meanwhile = std::thread::spawn(move || {
        injector.exempt();
        committing.commit(None)
    });
    until("a write or sync held", &window, &rig.injector, || window.failed().total() > 0);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!meanwhile.is_finished(), "a commit acknowledged while its disk held its writes");
    let failed = window.end();
    let acknowledged = super::within(HEALED_WITHIN, move || meanwhile.join().unwrap());
    assert_eq!(acknowledged, Ok(Ok(())), "the commit made while the disk stalled {failed:?}");
    rig.told.insert(extent, data);
    rig.healed(Paths { streams: true }, &failed);
}

/// The test's S3 server and the proxy its daemon reaches it through, served by a runtime of their
/// own, as long as they live.
struct Bucket {
    proxy: FaultProxy,
    server: bucket_cell::s3_server::S3Server,
    _runtime: tokio::runtime::Runtime,
}

impl Bucket {
    /// Makes this process a host whose daemon keeps its cells in an S3 server's bucket, through
    /// a proxy at its address: as [`host`], but for its bucket.
    fn host() -> Self {
        Self::host_at(FaultProxy::endpoint)
    }

    /// As [`Bucket::host`], the proxy named `localhost`, which the daemon's client resolves as it
    /// connects, as it resolves a cloud's name.
    fn host_by_name() -> Self {
        Self::host_at(|proxy| format!("http://localhost:{}", proxy.address().port()))
    }

    /// As [`Bucket::host`], the proxy at the endpoint `endpoint` makes of it.
    fn host_at(endpoint: impl FnOnce(&FaultProxy) -> String) -> Self {
        use bucket_cell::s3_server::{BUCKET, S3Server};
        // Its log on standard error, as `host`'s, set once.
        let _ = crate::logging::to_stderr();
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let server = runtime.block_on(async { S3Server::start(None) });
        let proxy = FaultProxy::start(server.address()).unwrap();
        // SAFETY: nextest runs each test in a process of its own, whose other threads don't read
        // the environment yet.
        unsafe {
            std::env::set_var("CLADEFSD_BUCKET", format!("s3://{BUCKET}/cells"));
            std::env::set_var("CLADEFSD_TOKEN", "1");
            for (name, value) in server.options() {
                std::env::set_var(name.to_ascii_uppercase(), value);
            }
            std::env::set_var("AWS_ENDPOINT", endpoint(&proxy));
        }
        Self { proxy, server, _runtime: runtime }
    }

    /// The keys of the segments it holds.
    fn segments(&self) -> Vec<String> {
        let bucket = self.server.bucket("cells");
        let listed = self._runtime.block_on(bucket_cell::bucket::list(&*bucket, "")).unwrap();
        listed
            .into_iter()
            .map(|meta| meta.key)
            .filter(|key| key.contains(bucket_cell::layout::SEGMENTS))
            .collect()
    }

    /// Recovers `cell` directly from the S3 server using `daemon`'s KMS and reads up to `len`
    /// bytes of `extent`.
    fn read_extent(
        &self,
        daemon: &crate::Daemon,
        cell: cladefs_core::CellId,
        extent: ExtentId,
        len: u64,
    ) -> Option<Vec<u8>> {
        let bucket = self.server.bucket("cells");
        let kms = cladefs_core::bucket::kms_on(&daemon.host).unwrap();
        self._runtime.block_on(async move {
            let head = bucket_cell::head::get(&*bucket, cell).await.unwrap()?;
            let cell_keys = bucket_cell::keys::CellKeys::of(cell, &head, kms);
            let ring =
                bucket_cell::keys::ring(&*bucket, &cell_keys, cell, &head, false).await.unwrap();
            let state = bucket_cell::recovery::recover_under(&*bucket, cell, None, &ring)
                .await
                .unwrap()
                .state;
            let location = state.extents.get(&extent)?;
            let budget = bucket_cell::fetch::Budget::new(bucket_cell::fetch::Limits::UNBOUNDED);
            let memory = bucket_cell::fetch::Memory::new();
            let _hold = memory.keys().hold(ring);
            let fetcher = bucket_cell::fetch::Fetcher::new(bucket, budget, memory, None);
            Some(
                fetcher
                    .read(extent, location, 0, len, bucket_cell::fetch::Priority::Demand)
                    .await
                    .unwrap(),
            )
        })
    }
}

/// How long a commit waits for its upload once the bucket is reached again: a connect's timeout
/// (`bucket_cell::client::Client::DEFAULT`, 5 s), the bucket's longest backoff (5 s) and
/// `object_store`'s (15 s), with room.
const UPLOADED_WITHIN: Duration = Duration::from_secs(60);

/// Each way a link or a server fails a bucket, and for how long: connects black-holed and
/// connections carrying nothing past the client's connect timeout, connections reset, requests
/// answered 503, 500 or 429, or read and never answered past the client's stall timeout.
const BUCKET_WINDOWS: [(Mode, Duration); 6] = [
    (Mode::BlackHole, Duration::from_secs(20)),
    (Mode::Reset, Duration::from_secs(3)),
    (Mode::Failing(bucket_cell::faults::Failing::Unavailable), Duration::from_secs(5)),
    (Mode::INTERNAL, Duration::from_secs(5)),
    (Mode::TOO_MANY, Duration::from_secs(5)),
    (Mode::Stall, Duration::from_secs(35)),
];

/// `extent`'s bytes, as a test writes them.
fn written(extent: ExtentId) -> Vec<u8> {
    pattern(extent.sequence as u8, 2 * BLOCK)
}

/// Board 15000, board 14869: a cell's bucket out of reach for a while, each of [`BUCKET_WINDOWS`]'
/// ways, a commit made meanwhile: once the bucket is reached again, the
/// commit made meanwhile is answered within [`UPLOADED_WITHIN`], a commit made then is
/// acknowledged within it too, and a VM process opens a cell anew; every commit acknowledged reads
/// back.
#[test]
fn cells_upload_again_once_their_bucket_is_reached_again() {
    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("cladefsd.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || crate::server::serve(listener));
    let cell = Arc::new(CellClient::connect(&socket, dir.path().join("cell"), 64 << 20).unwrap());
    let mut told = BTreeMap::new();
    let mut sequences = 1..;
    let mut next = || ExtentId { cell: cell.cell(), sequence: sequences.next().unwrap() };
    let extent = next();
    write(&cell, extent, 0, &written(extent)).unwrap();
    cell.commit(None).unwrap();
    told.insert(extent, written(extent));
    for (round, (mode, lasts)) in BUCKET_WINDOWS.into_iter().enumerate() {
        eprintln!("round {round}: the bucket {mode:?} for {lasts:?}");
        let extent = next();
        write(&cell, extent, 0, &written(extent)).unwrap();
        bucket.proxy.set_mode(mode);
        let committing = cell.clone();
        let meanwhile = std::thread::spawn(move || committing.commit(None));
        std::thread::sleep(lasts);
        bucket.proxy.set_mode(Mode::Serve);
        let mended = Instant::now();
        while !meanwhile.is_finished() {
            assert!(
                mended.elapsed() < UPLOADED_WITHIN,
                "the commit made while the bucket was {mode:?} unanswered {UPLOADED_WITHIN:?} \
                 after it mended: {:?}",
                bucket.proxy.counts()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let answered = mended.elapsed();
        match meanwhile.join().unwrap() {
            Ok(()) => drop(told.insert(extent, written(extent))),
            // Failed, it said so: the next commit makes its write durable.
            Err(errno) => eprintln!("round {round}: the commit made meanwhile failed {errno:?}"),
        }
        let extent = next();
        write(&cell, extent, 0, &written(extent)).unwrap();
        let committing = cell.clone();
        let then = super::within(UPLOADED_WITHIN, move || committing.commit(None));
        assert_eq!(then, Ok(Ok(())), "a commit once the bucket mended, after it was {mode:?}");
        told.insert(extent, written(extent));
        eprintln!(
            "round {round}: the commit made meanwhile answered {answered:?} after the bucket \
             mended, the next acknowledged {:?} after; the proxy counted {:?}",
            mended.elapsed(),
            bucket.proxy.counts()
        );
        let (socket, opened) = (socket.clone(), dir.path().join(format!("opened-{round}")));
        let opening = super::within(UPLOADED_WITHIN, move || {
            CellClient::connect(&socket, &opened, 16 << 20).map(drop).map_err(Failure::from)
        });
        assert_eq!(opening, Ok(Ok(())), "a cell opened once the bucket mended, after {mode:?}");
    }
    for (extent, data) in &told {
        assert_eq!(read(&cell, *extent, 0, data.len()).as_ref(), Ok(data), "{extent:?}, told");
    }
}

/// Board 18874: a bucket refusing listings (`Mode::RefuseLists`) or deletes (`Mode::RefuseDeletes`)
/// delays a writer's inline cleanup and counts the failures in the host's metrics, fails no commit,
/// and resumes inline cleanup with no daemon restart once the bucket serves again.
#[test]
fn inline_cleanup_survives_refused_deletes_and_listings() {
    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("cladefsd.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || crate::server::serve(listener));
    let daemon = crate::Daemon::process();
    assert!(daemon.inline_cleanup(), "inline cleanup must default on in tests");

    let cell = Arc::new(CellClient::connect(&socket, dir.path().join("cell"), 64 << 20).unwrap());
    let mut told = BTreeMap::new();
    let mut sequences = 1u64..;
    let mut next = || ExtentId { cell: cell.cell(), sequence: sequences.next().unwrap() };

    // Anchor one live extent that stays allocated across all fault windows.
    let anchor = next();
    let anchor_data = written(anchor);
    write(&cell, anchor, 0, &anchor_data).unwrap();
    cell.commit(None).unwrap();
    told.insert(anchor, anchor_data);

    let mut scratch: Option<ExtentId> = None;
    let mut churn_once = |keep: bool| {
        if let Some(old) = scratch.take() {
            cell.free(old).unwrap();
        }
        let extent = next();
        let data = written(extent);
        write(&cell, extent, 0, &data).unwrap();
        cell.commit(None).expect("refused lists/deletes must never fail a commit");
        if keep {
            told.insert(extent, data);
        } else {
            scratch = Some(extent);
        }
    };

    // Phase 1: bucket refuses listings -> commits succeed, cleanup is delayed, list errors counted.
    bucket.proxy.set_mode(Mode::RefuseLists);
    let mut saw_list_error = false;
    for i in 0..140 {
        churn_once(i == 0);
        if daemon.host.local().upload_metrics().cleanup_list_errors > 0 {
            saw_list_error = true;
            break;
        }
    }
    if !saw_list_error {
        saw_list_error = eventually(HEALED_WITHIN, Poll::Sleep(20), || {
            daemon.host.local().upload_metrics().cleanup_list_errors > 0
        });
    }
    assert!(
        saw_list_error,
        "expected cleanup_list_errors > 0 under Mode::RefuseLists, got {:?}",
        daemon.host.local().upload_metrics()
    );
    assert_eq!(
        daemon.host.local().upload_metrics().cleanup_deleted_objects,
        0,
        "no objects should be deleted while listings are refused"
    );

    // Phase 2: bucket refuses deletes -> commits still succeed, cleanup is delayed, delete errors counted.
    bucket.proxy.set_mode(Mode::RefuseDeletes);
    let mut saw_delete_error = false;
    for i in 0..140 {
        churn_once(i == 0);
        if daemon.host.local().upload_metrics().cleanup_delete_errors > 0 {
            saw_delete_error = true;
            break;
        }
    }
    if !saw_delete_error {
        saw_delete_error = eventually(HEALED_WITHIN, Poll::Sleep(20), || {
            daemon.host.local().upload_metrics().cleanup_delete_errors > 0
        });
    }
    assert!(
        saw_delete_error,
        "expected cleanup_delete_errors > 0 under Mode::RefuseDeletes, got {:?}",
        daemon.host.local().upload_metrics()
    );
    assert_eq!(
        daemon.host.local().upload_metrics().cleanup_deleted_objects,
        0,
        "no objects should be deleted while deletes are refused"
    );

    // Phase 3: bucket serves again with NO restart -> inline cleanup resumes and deletes dead data.
    bucket.proxy.set_mode(Mode::Serve);
    let mut saw_deleted = false;
    for i in 0..140 {
        churn_once(i == 0);
        if daemon.host.local().upload_metrics().cleanup_deleted_objects > 0 {
            saw_deleted = true;
            break;
        }
    }
    if !saw_deleted {
        saw_deleted = eventually(HEALED_WITHIN, Poll::Sleep(20), || {
            daemon.host.local().upload_metrics().cleanup_deleted_objects > 0
        });
    }
    let stats = daemon.host.local().upload_metrics();
    assert!(
        saw_deleted && stats.cleanup_deleted_objects > 0,
        "expected inline cleanup to resume after Mode::Serve, got {stats:?}"
    );
    assert!(stats.cleanup_rounds > 0);

    // Every live extent committed before, during, and after the fault windows reads back intact.
    for (extent, data) in &told {
        assert_eq!(read(&cell, *extent, 0, data.len()).as_ref(), Ok(data), "{extent:?}, told");
    }
}

/// Board 15000, board 14869: the daemon's bucket, at the endpoint `bucket` makes, reached while
/// its blocking threads are all held. A disk that stops answering holds the cells' I/O of 40 calls in
/// `cells::blocking`, which every control call's cell work runs in, `control::BLOCKING_THREADS` at
/// once at most: as calls that hang hold them (board 14867). The network is whole, and the bucket
/// answers: a request of the daemon's to its bucket on its runtime, on a connection of its own (its
/// pool's reset), answers within two connects' timeouts.
fn bucket_reached_while_the_daemons_blocking_threads_are_held(bucket: fn() -> Bucket) {
    use bucket_cell::Bucket as _;
    let rule = Rule::stall(fault_injection::syscalls::sync_calls())
        .threads(Threads::Named(vec!["cladefsd".into()]));
    let injector = Injector::install([&rule], fault_injection::seed());
    injector.exempt();
    let bucket = bucket();
    let dir = tempfile::tempdir().unwrap();
    let daemon = crate::Daemon::process();
    let objects = crate::cells::daemon_bucket().unwrap();
    let get = |objects: &Arc<bucket_cell::object_bucket::ObjectBucket>| {
        let objects = objects.clone();
        daemon.spawn(async move { objects.get("nothing-there").await.map(|object| object.bytes) })
    };
    let missing = Err(bucket_cell::bucket::Error::NotFound);
    assert_eq!(daemon.block_on(get(&objects)).unwrap(), missing, "the bucket reached at first");
    let window = injector.fault(rule.under(dir.path()));
    let holding: Vec<_> = (0..40)
        .map(|n| {
            let path = dir.path().join(n.to_string());
            daemon.spawn(crate::cells::blocking(move || {
                let file = std::fs::File::create(&path).map_err(|_| Errno::EIO)?;
                file.sync_all().map_err(|_| Errno::EIO)
            }))
        })
        .collect();
    let every = crate::control::BLOCKING_THREADS as u64;
    until("every blocking thread held", &window, &injector, || window.failed().total() >= every);
    // A request now connects anew: its pool's connections reset.
    bucket.proxy.set_mode(Mode::Reset);
    std::thread::sleep(Duration::from_millis(200));
    bucket.proxy.set_mode(Mode::Serve);
    let asked = get(&objects);
    let within = bucket_cell::client::Client::DEFAULT.connect * 2;
    let answered = daemon.block_on(async { tokio::time::timeout(within, asked).await });
    let failed = window.end();
    for held in holding {
        assert_eq!(daemon.block_on(held).unwrap(), Ok(()), "a held call, once the disk answered");
    }
    let answered = answered.map(|joined| joined.unwrap());
    assert_eq!(
        answered,
        Ok(missing),
        "the bucket asked while the disk held {failed:?}, the proxy counting {:?}",
        bucket.proxy.counts()
    );
}

/// Board 15000: the daemon's bucket at an address, which its client connects to resolving nothing,
/// is reached while its blocking threads are all held.
#[test]
fn a_bucket_at_an_address_is_reached_while_the_daemons_blocking_threads_are_held() {
    bucket_reached_while_the_daemons_blocking_threads_are_held(Bucket::host);
}

/// Board 15000, board 14869, board 15030: the daemon's bucket by name, as a cloud's is, which its
/// client resolves on dedicated DNS worker threads (`bucket_cell::client::Resolver`), is reached
/// even while all 32 of the daemon runtime's blocking threads are held by stalled cell work.
#[test]
fn a_bucket_by_name_is_reached_while_the_daemons_blocking_threads_are_held() {
    bucket_reached_while_the_daemons_blocking_threads_are_held(Bucket::host_by_name);
}

/// Wait for the daemon's control socket without blocking the runtime.
async fn connect_control(
    control_sock: &std::path::Path,
) -> crate::control::proto::cladefsd_client::CladefsdClient<tonic::transport::Channel> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(c) = crate::control::connect(control_sock).await {
            return c;
        }
        assert!(Instant::now() < deadline, "control socket never ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Board 14867: when object storage stalls and `TakeCell` (`CreateCell(cell != 0, capacity = 0)`)
/// clients time out and disconnect, the detached server-side control calls cancel at their
/// pre-mutation waits (`caller::until_gone`) instead of piling up in `calls_work` and wedging
/// `drain_daemon`.
#[test]
fn abandoned_take_cell_on_stalled_bucket_cancels_and_drains() {
    use crate::control::proto::{CellKind, CreateCellRequest, DropCellRequest};
    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());

    // Create a cell, drop it locally, then stall the S3 proxy so TakeCell waits on object storage.
    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    runtime
        .block_on(client.drop_cell(DropCellRequest { tenant: created.tenant, cell: created.cell }))
        .unwrap();

    bucket.proxy.set_mode(Mode::Stall);

    // Fire several TakeCell(capacity = 0) calls, waiting on every round until the server has
    // entered the handler (`calls_work == 1`) AND the stalled head GET has reached the S3 proxy
    // before aborting the client stream. Verify each call cancels promptly and releases both
    // `calls_work` and its `DiskPool` reservation before the next round.
    for round in 0..5 {
        let before_requests = bucket.proxy.counts().requests;
        let mut rpc_client = client.clone();
        let req = CreateCellRequest {
            capacity: 0,
            tenant: created.tenant,
            cell: created.cell,
            kind: CellKind::Disk as i32,
            ..Default::default()
        };
        let call = runtime.spawn(async move { rpc_client.create_cell(req).await });
        eventually(Duration::from_secs(5), Poll::Sleep(10), || {
            daemon.calls_work.count() == 1 && bucket.proxy.counts().requests > before_requests
        });
        assert_eq!(
            daemon.calls_work.count(),
            1,
            "round {round}: TakeCell must be active on the server before client disconnect"
        );
        assert!(
            bucket.proxy.counts().requests > before_requests,
            "round {round}: TakeCell must reach the stalled head GET before client disconnect"
        );
        call.abort();
        // Aborted JoinHandle returns `Err(JoinError::is_cancelled)`; ignore the expected abort.
        let _ = runtime.block_on(call);
        eventually(Duration::from_secs(5), Poll::Sleep(20), || daemon.calls_work.count() == 0);
        assert_eq!(
            daemon.calls_work.count(),
            0,
            "round {round}: abandoned TakeCell must cancel and release calls_work"
        );
    }

    // Daemon drain must succeed cleanly even while the bucket is still stalled.
    let drained = daemon.block_on(crate::drain::drain_daemon(daemon, Duration::from_secs(5)));
    assert_eq!(drained, Ok(()), "drain must not wedge on abandoned TakeCell calls");
    bucket.proxy.set_mode(Mode::Serve);
}

/// Regression for ci-7889c9b1 (`zonal_gcs_buckets_keep_what_was_told` seed 20261231211251): when
/// object storage stalls while a host has a `Staged` or `Offered` handover directory (`Found::AskHead`)
/// and a `DropCell` caller times out and disconnects, `copies::settle` must cancel promptly at
/// `caller::until_gone` instead of staying stuck in `calls_work` and waking up later to drop a live
/// copy once the bucket recovers.
#[test]
fn abandoned_drop_cell_on_stalled_bucket_cancels_and_preserves_cell() {
    use crate::control::proto::{
        CellKind, CreateCellRequest, DropCellRequest, StatCellRequest, SyncCellRequest,
    };
    use crate::disks::CopyState;
    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    runtime
        .block_on(client.sync_cell(SyncCellRequest { tenant: created.tenant, cell: created.cell }))
        .unwrap();
    let cell_id = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let pool = daemon.disk_pool().expect("managed disk pool");
    let copies = pool.copies(cell_id);
    assert_eq!(copies.len(), 1, "created cell must have one managed directory");
    let cell_path = copies[0].path.clone();
    // Mark the directory `Staged` so `DiskPool::find` returns `Found::AskHead` and `DropCell`
    // queries `<C>head` via `copies::settle`.
    pool.set(cell_id, &cell_path, CopyState::Staged);

    bucket.proxy.set_mode(Mode::Stall);

    for round in 0..3 {
        let before_requests = bucket.proxy.counts().requests;
        let mut rpc_client = client.clone();
        let req = DropCellRequest { tenant: created.tenant, cell: created.cell };
        let call = runtime.spawn(async move { rpc_client.drop_cell(req).await });
        eventually(Duration::from_secs(5), Poll::Sleep(10), || {
            daemon.calls_work.count() == 1 && bucket.proxy.counts().requests > before_requests
        });
        assert_eq!(
            daemon.calls_work.count(),
            1,
            "round {round}: DropCell must be active on the server before client disconnect"
        );
        assert!(
            bucket.proxy.counts().requests > before_requests,
            "round {round}: DropCell must reach the stalled copies::settle head GET"
        );
        call.abort();
        let join_err = runtime.block_on(call).expect_err("aborted client RPC must not succeed");
        assert!(join_err.is_cancelled(), "round {round}: client RPC must end cancelled");
        eventually(Duration::from_secs(5), Poll::Sleep(20), || daemon.calls_work.count() == 0);
        assert_eq!(
            daemon.calls_work.count(),
            0,
            "round {round}: abandoned DropCell must cancel and release calls_work"
        );
    }

    // Restore `CopyState::Cell` and unstall the bucket: `calls_work == 0` already ensures every
    // abandoned `DropCell` exited, and `StatCell` + `SyncCell` verify the live cell and its
    // metadata remained intact before a fresh `DropCell` and `drain_daemon`.
    pool.set(cell_id, &cell_path, CopyState::Cell);
    bucket.proxy.set_mode(Mode::Serve);
    let stat = runtime
        .block_on(client.stat_cell(StatCellRequest { tenant: created.tenant, cell: created.cell }))
        .expect("preserved cell must still stat cleanly after abandoned DropCell")
        .into_inner();
    assert_eq!(stat.capacity, 4 << 20);
    runtime
        .block_on(client.sync_cell(SyncCellRequest { tenant: created.tenant, cell: created.cell }))
        .expect("preserved cell must still sync cleanly after abandoned DropCell");
    runtime
        .block_on(client.drop_cell(DropCellRequest { tenant: created.tenant, cell: created.cell }))
        .unwrap();

    let drained = daemon.block_on(crate::drain::drain_daemon(daemon, Duration::from_secs(5)));
    assert_eq!(drained, Ok(()), "drain must not wedge on abandoned DropCell calls");
}

/// Board 17395: a drain fails when an uploader stops for a failure of the host's own, commits it
/// acknowledged not uploaded: a host whose disk goes with it (an instance's NVMe) is ended once
/// its daemon exits cleanly, and those commits with it. One cell alone is open, its commits in the
/// segment it fills, which its uploader closes as the drain stops it: that gathering fails.
#[test]
fn a_drain_fails_when_an_uploader_stops_with_commits_not_uploaded() {
    const WITHIN: Duration = Duration::from_secs(60);
    let reads = Rule::stall(fault_injection::syscalls::read_calls()).threads(the_daemons());
    let injector = Injector::install([&reads], fault_injection::seed());
    injector.exempt();
    let bucket = Bucket::host();
    let daemon = crate::Daemon::process();
    // No uploader's timer closes the segment before the drain does.
    daemon.default_upload_interval.set(Duration::from_secs(3600)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("cladefsd.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || crate::server::serve(listener));
    let (cell, _port) = vm(&socket, dir.path(), "cell");
    let extent = |sequence| ExtentId { cell: cell.cell(), sequence };
    write(&cell, extent(1), 0, &pattern(1, BLOCK)).unwrap();
    cell.commit(None).unwrap();
    let uploaded = bucket.segments();
    assert!(!uploaded.is_empty(), "no segment uploaded by a commit that waits for one");

    // Acknowledged as an `Fsync::Ordered` cell's are.
    write(&cell, extent(2), 0, &pattern(2, BLOCK)).unwrap();
    cell.commit_ordered(None).unwrap();
    fail::cfg("upload::gather", "return").unwrap();
    let began = Instant::now();
    let drained = daemon.block_on(crate::drain::drain_daemon(daemon, WITHIN));
    let took = began.elapsed();
    fail::remove("upload::gather");
    assert_eq!(bucket.segments(), uploaded, "the commit was uploaded before its uploader failed");
    let left = drained.expect_err("a clean drain, an acknowledged commit not uploaded");
    assert!(
        !left.health && took < WITHIN,
        "the drain failed for another reason than its uploader's: {left}"
    );
    assert_eq!((left.uploaders, left.unuploaded), (0, 1), "{left}");
    // What a drain says of it, it says from memory: a disk that stopped answering, as may have
    // failed the uploader, would hold it past its time. The daemon's reads of the cell's files are
    // held, on whichever of its threads, and it answers all the same.
    let window = injector.fault(reads.under(&dir.path().canonicalize().unwrap()));
    let again = daemon.spawn(crate::drain::drain_daemon(daemon, WITHIN));
    let again = daemon.block_on(async { tokio::time::timeout(ANSWERED_WITHIN, again).await });
    let held = window.end();
    let again = again.unwrap_or_else(|_| panic!("the drain waited for the disk: {held:?}"));
    let left = again.unwrap().expect_err("a clean drain, the commit not uploaded since");
    assert_eq!((left.uploaders, left.unuploaded), (0, 1), "{left}");
    // Its directory gone, its commits with it, there is nothing left to say of it.
    let host = daemon.host.local();
    assert!(host.unuploaded().iter().all(|left| left.id == cell.cell()));
    local_cell::remove_cell_dir_on(host, &dir.path().join("cell")).unwrap();
    assert_eq!(host.unuploaded(), []);
}

/// The process's daemon, its cells and its control API's socket in `dir`; a runtime for a client's
/// calls, and the client.
fn controlled(
    dir: &std::path::Path,
) -> (
    &'static Arc<crate::Daemon>,
    tokio::runtime::Runtime,
    crate::control::proto::cladefsd_client::CladefsdClient<tonic::transport::Channel>,
) {
    let control_sock = dir.join("control.sock");
    let grants_dir = dir.join("grants");
    std::fs::create_dir(&grants_dir).unwrap();
    let daemon = crate::Daemon::process();
    daemon.configure_disks(&[dir.join("disk0")]).unwrap();
    let listener = UnixListener::bind(&control_sock).unwrap();
    std::thread::spawn(move || {
        // It serves until the process ends.
        let _ = crate::control::serve_control_on(daemon, listener, grants_dir);
    });
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let client = runtime.block_on(connect_control(&control_sock));
    (daemon, runtime, client)
}

/// A DropCell takes the cell's description out first. While its directory's sync fails, asked again
/// or not, it removes nothing else: a power loss could bring the description back, and with it a
/// cell whose files are gone (board 19979). Once the disk works again, the drop ends.
#[test]
fn a_drop_removes_nothing_before_the_description_is_surely_gone() {
    use crate::control::proto::{CellKind, CreateCellRequest, DropCellRequest};
    let syncs = fault_injection::syscalls::sync_calls().into_iter();
    let rule = Rule::new(syncs.map(|call| (call, vec![libc::EIO]))).threads(the_daemons());
    let injector = Injector::install([&rule], fault_injection::seed());
    injector.exempt();
    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());
    let making =
        CreateCellRequest { capacity: 4 << 20, kind: CellKind::Disk as i32, ..Default::default() };
    let made = runtime.block_on(client.create_cell(making)).unwrap().into_inner();
    let dropping = DropCellRequest { tenant: made.tenant, cell: made.cell };
    let cell = cladefs_core::CellId { tenant: made.tenant, id: made.cell };
    let path = daemon.cell_path(cell).expect("a cell made is in the pool");
    let files = || {
        let entries = std::fs::read_dir(&path).unwrap();
        entries.map(|entry| entry.unwrap().file_name()).collect::<std::collections::BTreeSet<_>>()
    };
    // Its opening closes behind CreateCell's answer.
    eventually(HEALED_WITHIN, Poll::Sleep(10), || daemon.cleanup_work.count() == 0);

    let failing = injector.fault(rule.under(&path));
    runtime.block_on(client.drop_cell(dropping)).unwrap_err();
    let left = files();
    assert!(left.contains(std::ffi::OsStr::new(local_cell::DELETED)), "{left:?}");
    assert!(left.len() > 1, "{left:?}");
    for _ in 0..3 {
        runtime.block_on(client.drop_cell(dropping)).unwrap_err();
        assert_eq!(files(), left);
    }
    assert!(failing.end().total() > 0);
    runtime.block_on(client.drop_cell(dropping)).unwrap();
    assert!(!path.exists());
}

/// While a `CreateCell(cell != 0)` is in flight (before publishing the canonical directory on disk),
/// a concurrent `CreateCell` for the same cell must receive `FailedPrecondition` (`Errno::EBUSY`),
/// never `AlreadyExists` (`Errno::EEXIST`), because `DropCell` only sees published on-disk cells
/// (`NotFound` / `Errno::ENOENT`). Once the first take publishes the cell, a duplicate `CreateCell`
/// returns `AlreadyExists` and `DropCell` finds and removes it.
#[test]
fn concurrent_take_cell_returns_ebusy_not_already_exists_while_in_flight() {
    use crate::control::proto::{CellKind, CreateCellRequest, DropCellRequest};
    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    runtime
        .block_on(client.drop_cell(DropCellRequest { tenant: created.tenant, cell: created.cell }))
        .unwrap();

    let cell_id = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    bucket.proxy.set_mode(Mode::Stall);
    let take_req = CreateCellRequest {
        capacity: 4 << 20,
        token: Some(2),
        tenant: created.tenant,
        cell: created.cell,
        kind: CellKind::Disk as i32,
        ..Default::default()
    };
    let mut first_client = client.clone();
    let first_req = take_req.clone();
    let first_take = runtime.spawn(async move { first_client.create_cell(first_req).await });
    eventually(Duration::from_secs(5), Poll::Sleep(10), || {
        daemon.disk_pool().is_some_and(|pool| pool.is_cell_reserved(cell_id))
    });
    assert!(
        daemon.disk_pool().is_some_and(|pool| pool.is_cell_reserved(cell_id)),
        "first TakeCell must hold pool.reserve_cell before the concurrent TakeCell runs"
    );

    // A concurrent TakeCell while the first holds `pool.reserve_cell` must report `EBUSY`
    // (`FailedPrecondition`), never `AlreadyExists`, matching `DropCell`'s `NotFound` (`ENOENT`).
    let second_err = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), client.create_cell(take_req.clone())).await
        })
        .expect("concurrent TakeCell must fail fast with EBUSY rather than stall")
        .unwrap_err();
    assert_eq!(
        second_err.code(),
        tonic::Code::FailedPrecondition,
        "in-flight TakeCell must return FailedPrecondition (EBUSY), got {second_err:?}"
    );
    assert_eq!(
        crate::control::errno(&second_err),
        Some(cladefs_core::Errno::EBUSY),
        "in-flight TakeCell errno must be EBUSY, got {second_err:?}"
    );
    let drop_err = runtime
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                client.drop_cell(DropCellRequest { tenant: created.tenant, cell: created.cell }),
            )
            .await
        })
        .expect("DropCell of unpublished in-flight cell must answer promptly")
        .unwrap_err();
    assert_eq!(
        drop_err.code(),
        tonic::Code::NotFound,
        "DropCell of unpublished in-flight cell must return NotFound, got {drop_err:?}"
    );

    // Unstall the bucket so the first take finishes publishing on disk.
    bucket.proxy.set_mode(Mode::Serve);
    runtime.block_on(first_take).unwrap().expect("first TakeCell must succeed once unstalled");

    // Once published on disk, duplicate TakeCell returns AlreadyExists and DropCell removes it.
    let dup_err = runtime.block_on(client.create_cell(take_req)).unwrap_err();
    assert_eq!(
        dup_err.code(),
        tonic::Code::AlreadyExists,
        "published cell duplicate TakeCell must return AlreadyExists, got {dup_err:?}"
    );
    runtime
        .block_on(client.drop_cell(DropCellRequest { tenant: created.tenant, cell: created.cell }))
        .expect("DropCell must succeed after TakeCell published the cell");
}

/// Board 14867 (hotbed review 266 #1451, review 264 #1447): when a closed-cell `SyncCell` client
/// disconnects while waiting on a path hold, `calls_work` drops to 0 immediately while the
/// drain-tracked background sync (`cleanup_work`) stays alive, acquires the hold once released,
/// opens and syncs the cell, and lets `drain_daemon` complete cleanly.
#[test]
fn abandoned_closed_sync_cell_while_path_held_still_runs_and_drains() {
    use crate::control::proto::{CellKind, CreateCellRequest, SyncCellRequest};
    let rule = Rule::stalled_disk().threads(the_daemons());
    let injector = Injector::install([&rule], fault_injection::seed());
    injector.exempt();
    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    let cell_id = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let cell_dir = daemon.cell_path(cell_id).expect("created cell must be registered in DiskPool");
    let objects = crate::cells::daemon_bucket().unwrap();
    // CreateCell answers once the cell is made here: its head is created behind, and its opening
    // closes behind, in `cleanup_work` (doc-33, board 16305). Both done before the path is held,
    // so that the head is there to compare and the only work of the cell's after is the sync's.
    let made = Instant::now() + HEALED_WITHIN;
    let epoch_before = loop {
        let head = daemon.block_on(bucket_cell::head::get(&*objects, cell_id)).unwrap();
        if let Some(head) = head
            && daemon.cleanup_work.count() == 0
        {
            break head.epoch;
        }
        assert!(Instant::now() < made, "CreateCell's head made and its opening closed behind");
        std::thread::sleep(Duration::from_millis(10));
    };

    // Hold the cell's path in `daemon.table` (simulating e.g. a concurrent `PlaceCell`).
    let path_hold = daemon
        .block_on(
            daemon.table.hold_async(&crate::cells::cell_dir_key(&cell_dir), Duration::from_secs(5)),
        )
        .unwrap();

    // Issue `SyncCell` and wait until both `calls_work` and `cleanup_work` are active.
    let mut rpc_client = client.clone();
    let call = runtime.spawn(async move {
        rpc_client.sync_cell(SyncCellRequest { tenant: created.tenant, cell: created.cell }).await
    });
    eventually(Duration::from_secs(5), Poll::Sleep(10), || {
        daemon.calls_work.count() == 1 && daemon.cleanup_work.count() == 1
    });
    assert_eq!(daemon.calls_work.count(), 1, "SyncCell RPC must be active");
    assert_eq!(daemon.cleanup_work.count(), 1, "SyncCell must register cleanup_work before hold");

    // Disconnect the client while the sync is still blocked on `path_hold`.
    call.abort();
    // Aborted JoinHandle returns `Err(JoinError::is_cancelled)`; ignore the expected abort.
    let _ = runtime.block_on(call);
    eventually(Duration::from_secs(5), Poll::Sleep(10), || daemon.calls_work.count() == 0);
    assert_eq!(daemon.calls_work.count(), 0, "abandoned SyncCell must free calls_work immediately");
    assert_eq!(
        daemon.cleanup_work.count(),
        1,
        "detached closed-cell SyncCell must keep running in cleanup_work while path is held"
    );

    // Release the path hold, the daemon's disk holding its writes and syncs unanswered for a while:
    // the detached sync must acquire the hold and open the cell, which writes to the cell's disk,
    // nothing else of the daemon's writing there meanwhile. (Its head's epoch tells nothing: under
    // doc-33 an opening goes on from the taking CreateCell's opening left on this host, writing no
    // head, `local_cell`'s takings, board 16305.) Once the disk answers, it syncs and closes the
    // cell, and `cleanup_work` drops to 0.
    let window = injector.fault(rule.under(dir.path()));
    drop(path_hold);
    until("the detached SyncCell's opening writing to the cell's disk", &window, &injector, || {
        window.failed().total() > 0
    });
    drop(window.end());
    eventually(HEALED_WITHIN, Poll::Sleep(10), || daemon.cleanup_work.count() == 0);
    assert_eq!(daemon.cleanup_work.count(), 0, "detached SyncCell must complete once hold drops");
    let epoch_after = daemon
        .block_on(bucket_cell::head::get(&*objects, cell_id))
        .unwrap()
        .expect("head exists")
        .epoch;
    assert_eq!(
        epoch_after, epoch_before,
        "an opening of a cell on the host that last opened it goes on from its taking, taking it \
         anew never (doc-33)"
    );

    let drained = daemon.block_on(crate::drain::drain_daemon(daemon, Duration::from_secs(5)));
    assert_eq!(drained, Ok(()), "drain must succeed after detached SyncCell finishes");
}

use super::surfaces::{Handshake, Services, Surface, memory_session};

impl Rig {
    /// The managed paths use the same process and storage throughout.
    /// Start every client on an exempt thread, including its tonic runtime.
    fn probe(services: &Services, surface: Surface, round: usize) -> Result<(), Failure> {
        match surface {
            Surface::VmSocket => {
                CellClient::connect_new(&services.socket, 0, 16 << 20).map(drop).map_err(Into::into)
            }
            Surface::GuestStream => services.stream(&services.guest),
            Surface::Disk => services.stream(&services.disk),
            Surface::MemoryBackend => memory_session(
                &services.dir.path().join(format!("memory-{round}")),
                Handshake::Valid,
            ),
            Surface::ExportVsock => services.export(false),
            Surface::Control => services.stat(),
            Surface::Granted => {
                let cell = CellClient::connect_new(&services.granted, 2, 16 << 20)?;
                assert_eq!(cell.tenant(), 2);
                let extent = ExtentId { cell: cell.cell(), sequence: 1 };
                let data = pattern(0x43, BLOCK);
                write(&cell, extent, 0, &data)?;
                cell.commit(None)?;
                assert_eq!(read(&cell, extent, 0, BLOCK)?, data);
                Ok(())
            }
            Surface::Peer => match services.peer_part(0) {
                Err(status) if status.code() == tonic::Code::NotFound => Ok(()),
                other => Err(Failure::Other(format!("missing peer part: {other:?}"))),
            },
        }
    }
}

#[test]
fn managed_surfaces_recover_after_fault_windows() {
    let mut accepts = Rule::descriptors()
        .threads(the_daemons())
        .only(|(call, _)| [libc::SYS_accept, libc::SYS_accept4].contains(&call.nr));
    for (_, errors) in &mut accepts.calls {
        *errors = vec![libc::EMFILE];
    }
    let full = Rule::no_space().threads(the_daemons());
    let stall = Rule::stalled_disk().threads(the_daemons());
    let io_error = Rule::failing_disk().threads(the_daemons());
    // The S3 service and its proxy represent a remote machine. Only
    // threads started after installation inherit the daemon's filter.
    let bucket = Bucket::host();
    let injector = Injector::install([&accepts, &full, &io_error, &stall], fault_injection::seed());
    injector.exempt();
    let services = Arc::new(Services::start());
    let prove = |round: usize| {
        for &surface in Surface::ALL {
            let services = services.clone();
            let result = exempt_within(&injector, HEALED_WITHIN, move || {
                Rig::probe(&services, surface, round)
            });
            assert_eq!(result, Ok(()), "round {round}, {surface:?}");
        }
        services.honest(round as u64 + 1).unwrap();
    };
    prove(0);
    for (index, (rule, expected)) in [
        (Some(accepts), Some(Errno::EMFILE)),
        (Some(full.under(services.dir.path())), Some(Errno::ENOSPC)),
        (Some(io_error.under(services.dir.path())), Some(Errno::EIO)),
        (Some(stall.under(services.dir.path())), None),
        (None, Some(Errno::EIO)),
    ]
    .into_iter()
    .enumerate()
    {
        let before = bucket.proxy.counts().requests;
        let window = rule.map(|r| injector.fault(r));
        if window.is_none() {
            bucket.proxy.set_mode(Mode::INTERNAL);
        }
        let probes: Vec<_> = Surface::ALL
            .iter()
            .map(|&surface| {
                let (injector, services) = (injector.clone(), services.clone());
                std::thread::spawn(move || {
                    injector.exempt();
                    (surface, Rig::probe(&services, surface, 100 + index))
                })
            })
            .collect();
        if let Some(window) = window {
            until("managed service fault", &window, &injector, || window.failed().total() > 0);
            std::thread::sleep(Duration::from_millis(150));
            window.end();
        } else {
            assert!(
                eventually(HEALED_WITHIN, Poll::Sleep(10), || bucket.proxy.counts().requests
                    != before),
                "no bucket request during outage"
            );
            bucket.proxy.set_mode(Mode::Serve);
        }
        let results = super::within(ANSWERED_WITHIN, move || {
            probes.into_iter().map(|p| p.join().unwrap()).collect::<Vec<_>>()
        })
        .expect("managed calls hung");
        for (surface, result) in results {
            match result {
                Ok(()) => {}
                Err(Failure::Errno(errno)) => {
                    assert_eq!(Some(errno), expected, "window {index}, {surface:?}");
                }
                Err(Failure::Other(message)) if matches!(surface, Surface::MemoryBackend) => {
                    // A one-shot VM listener reports accept errors to its owner.
                    assert_eq!(expected, Some(Errno::EMFILE));
                    assert!(message.contains("accepting: Too many open files"), "{message}");
                }
                // Peer responses carry gRPC statuses instead of a host errno.
                Err(Failure::Other(message)) => {
                    assert!(
                        expected.is_some() && matches!(surface, Surface::Peer),
                        "window {index}, {surface:?}: {message}"
                    );
                }
            }
        }
        prove(index + 1);
    }
    Arc::into_inner(services).expect("all probes joined").finish();
}

/// Regression test for ci-d554adc1 (Cluster E): overwriting `Leftover::Making` with
/// `Leftover::Removal` (or `Leftover::Empty`) in `DiskPool::leftovers` after a failed `DropCell` /
/// `DeleteCell` must still clean up an `unmade` directory on `copies::sweep_all` instead of
/// returning `Ok(())` and forgetting it on disk.
#[test]
fn sweep_all_cleans_unmade_dir_after_removal_leftover_overwrite() {
    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, _client) = controlled(dir.path());
    let pool = daemon.disk_pool().expect("disk pool configured");
    let disk = &pool.disks()[0];
    let cell = cladefs_core::CellId { tenant: 0, id: 0x1234_5678 };

    for tag in [crate::disks::Leftover::Removal, crate::disks::Leftover::Empty] {
        let path =
            runtime.block_on(pool.new_dir(disk, cell, crate::disks::CopyState::Cell)).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        local_cell::left_unmade_on(daemon.host.local(), &path);
        pool.leave(cell, &path, crate::disks::Leftover::Making);
        // Simulate a failed DeleteCell/DropCell overwriting the Making leftover tag.
        pool.leave(cell, &path, tag);

        runtime.block_on(crate::copies::sweep_all(daemon));
        assert!(
            !path.exists(),
            "sweep_all leaked unmade dir {} after leftover tag {tag:?}",
            path.display()
        );
    }
}

/// Regression test for `cells::make_version` when `keep_last.is_some()`:
/// 1. Caller cancellation before entering `make_version_at` must abort cleanly without cutting a
///    version once the cell becomes available (board 20058).
/// 2. If the caller disconnects after `make_version_at` commits while upload is still in flight,
///    the detached task must stay tracked in `daemon.cleanup_work` until upload and cache
///    invalidation finish so `drain_daemon` waits for it instead of observing `cleanup == 0` with
///    an untracked uploader still open.
#[test]
fn make_version_keep_last_tracks_cleanup_and_aborts_before_commit_on_cancel() {
    use crate::control::proto::{CellKind, CreateCellRequest};
    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());
    let making =
        CreateCellRequest { capacity: 4 << 20, kind: CellKind::Disk as i32, ..Default::default() };
    let made = runtime.block_on(client.create_cell(making)).unwrap().into_inner();
    let cell = cladefs_core::CellId { tenant: made.tenant, id: made.cell };
    let path = daemon.cell_path(cell).expect("a cell made is in the pool");
    eventually(HEALED_WITHIN, Poll::Sleep(10), || daemon.cleanup_work.count() == 0);

    // Part A: hold the cell so `make_version(Some(6))` blocks before opening/cutting; cancel the
    // caller while the hold is active and verify no version is cut after releasing the hold.
    daemon.block_on(async {
        let hold = crate::cells::hold(daemon, &path).await.unwrap();
        let (cancel_tx, cancel_rx) = futures::channel::oneshot::channel::<()>();
        let d = Arc::clone(daemon);
        let p = path.clone();
        let call = tokio::spawn(cladefs_core::caller::with_cancel(cancel_rx, async move {
            crate::cells::make_version(&d, p, Some(6)).await
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(cancel_tx);
        let res = tokio::time::timeout(ANSWERED_WITHIN, call)
            .await
            .expect("cancelled make_version hung")
            .unwrap();
        assert_eq!(res.unwrap_err().errno, Errno::ECONNABORTED);
        drop(hold);
        tokio::time::timeout(HEALED_WITHIN, daemon.cleanup_work.done())
            .await
            .expect("cleanup_work did not settle after cancelled make_version");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let versions = crate::cells::versions(daemon, path.clone()).await.unwrap();
        assert!(
            versions.is_empty(),
            "cancelled make_version(keep_last=Some) must not cut a version after caller left: \
             {versions:?}"
        );
    });

    // Part B: pause `writer::state` so `make_version(Some(6))` commits locally and blocks inside
    // `uploaded_detailed`; disconnect the caller and assert `daemon.cleanup_work` stays > 0 until
    // upload finishes.
    fail::cfg("writer::state", "pause").unwrap();
    daemon.block_on(async {
        let (cancel_tx, cancel_rx) = futures::channel::oneshot::channel::<()>();
        let d = Arc::clone(daemon);
        let p = path.clone();
        let call = tokio::spawn(cladefs_core::caller::with_cancel(cancel_rx, async move {
            crate::cells::make_version(&d, p, Some(6)).await
        }));
        // Wait for `make_version` to open the cell and start uploading.
        tokio::time::timeout(HEALED_WITHIN, async {
            let mut uploaders = cladefs_core::bucket::uploaders_on(&daemon.host);
            // Wait until the uploader for the version cut is running.
            let _ = uploaders.wait_for(|&n| n > 0).await;
        })
        .await
        .expect("make_version did not start uploader");
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(cancel_tx);
        let res = tokio::time::timeout(ANSWERED_WITHIN, call)
            .await
            .expect("cancelled make_version hung during upload")
            .unwrap();
        assert_eq!(res.unwrap_err().errno, Errno::ECONNABORTED);
        assert!(
            daemon.cleanup_work.count() > 0,
            "detached make_version(keep_last=Some) upload must stay tracked in cleanup_work"
        );
        fail::remove("writer::state");
        tokio::time::timeout(HEALED_WITHIN, daemon.cleanup_work.done())
            .await
            .expect("cleanup_work did not drain after unpausing writer::state");
        let versions = crate::cells::versions(daemon, path.clone()).await.unwrap();
        assert_eq!(versions.len(), 1, "committed version should finish uploading: {versions:?}");
    });
}

/// Copies `src` recursively to `dst` for test staging of a handover target copy directory.
fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// Installs a failpoint callback that notifies `entered` and blocks until `release` is sent or
/// dropped.
fn pause_failpoint(name: &str) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    fail::cfg_callback(name, move || {
        if entered_tx.send(()).is_err() {
            return;
        }
        if let Ok(rx) = release_rx.lock() {
            // Wait until the test releases or drops the sender on teardown.
            let _ = rx.recv();
        }
    })
    .unwrap();
    (entered_rx, release_tx)
}

/// Regression test for `k8s_rolling_churn` nightly #48 `drain_wedge`:
/// when a draining host still holds a `CopyState::Offered` copy whose `<C>head` still names it at
/// the offer's `swaps` (an abandoned or interrupted handover) with unuploaded local commits,
/// `drain_daemon` must withdraw the standing offer on `<C>head` before clearing `OFFERED`, upload
/// its commits to the bucket, and exit cleanly instead of spinning forever in `unattended::finish`.
#[test]
fn drain_withdraws_standing_offered_copy_and_uploads_local_commits() {
    use crate::control::proto::{CellKind, CreateCellRequest};
    use crate::disks::CopyState;
    use bucket_cell::head::handover::{Offer, Target, move_cell};
    use cladefs_core::cell_dir::{HandOver, OFFERED};

    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());
    crate::unattended::start(daemon).unwrap();
    daemon.default_upload_interval.set(Duration::from_secs(3600)).unwrap();

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    let cell = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let path = daemon.cell_path(cell).expect("created cell must be in the disk pool");

    // Write an acknowledged local commit while pausing S3 segment uploads so the cell holds
    // commits on this host alone, then close and mark it as an active standing handover offer.
    let vm_sock = dir.path().join("vms.sock");
    let listener = UnixListener::bind(&vm_sock).unwrap();
    std::thread::spawn(move || crate::server::serve(listener));
    let guest = Arc::new(CellClient::connect_cell(&vm_sock, cell).unwrap());
    let ext1 = ExtentId { cell: guest.cell(), sequence: 1 };
    let ext2 = ExtentId { cell: guest.cell(), sequence: 2 };
    write(&guest, ext1, 0, &pattern(7, BLOCK)).unwrap();
    guest.commit(None).unwrap();

    fail::cfg("upload::gather", "return").unwrap();
    let expected = pattern(8, BLOCK);
    write(&guest, ext2, 0, &expected).unwrap();
    guest.commit_ordered(None).unwrap();
    drop(guest);
    assert!(
        eventually(HEALED_WITHIN, Poll::Sleep(10), || daemon.connections_work.count() == 0),
        "guest connection did not close before drain"
    );
    fail::remove("upload::gather");
    assert_eq!(
        bucket.read_extent(daemon, cell, ext2, BLOCK as u64),
        None,
        "commit 2 must still be local-only before drain"
    );

    let head_before = daemon.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head")
    });
    let old_offer = Offer::of(&head_before).expect("live offer");
    let said = HandOver {
        plan: [0x11; 32],
        swaps: Some(head_before.swaps),
        target: 0,
        digest: [0x22; 32],
    };
    let pool = daemon.disk_pool().expect("disk pool");
    pool.set(cell, &path, CopyState::Offered);
    said.write_on(daemon.host.local(), &path, OFFERED).unwrap();
    daemon.host.local().count_handing_over(&path, cell);

    // Pause `handover::withdraw` so we prove drain actually withdraws `<C>head` before removing
    // the local `OFFERED` marker.
    let (withdraw_entered, release_withdraw) = pause_failpoint("handover::withdraw");
    let drain = daemon.spawn(crate::drain::drain_daemon(daemon, Duration::from_secs(5)));
    withdraw_entered
        .recv_timeout(HEALED_WITHIN)
        .expect("drain must invoke handover::withdraw for a standing OFFERED copy");
    assert!(
        path.join(OFFERED).exists(),
        "OFFERED marker must remain on disk until handover::withdraw succeeds"
    );
    assert_eq!(pool.state(cell, &path), Some(CopyState::Offered));

    drop(release_withdraw);
    fail::remove("handover::withdraw");
    let drained = daemon.block_on(drain).unwrap();
    assert_eq!(
        drained,
        Ok(()),
        "drain must withdraw a standing Offered copy instead of spinning in unattended::finish"
    );

    let (head_after, stale_move) = runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        let head = bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head");
        let moved = move_cell(
            &*b,
            cell,
            &old_offer,
            Target {
                holder: head_before.holder,
                token: head_before.token,
                copy: head_before.copy.unwrap_or(1).wrapping_add(100).max(1),
            },
        )
        .await;
        (head, moved)
    });
    assert!(
        head_after.swaps > head_before.swaps,
        "standing offer must be withdrawn (swaps bumped from {} to {})",
        head_before.swaps,
        head_after.swaps
    );
    assert!(
        matches!(stale_move, Err(bucket_cell::Error::Stale)),
        "competing move_cell with withdrawn offer must be fenced as Stale, got {stale_move:?}"
    );
    assert!(!path.join(OFFERED).exists(), "OFFERED marker must be removed after drain withdrawal");
    assert_eq!(
        bucket.read_extent(daemon, cell, ext2, BLOCK as u64),
        Some(expected),
        "local-only commit 2 payload in the Offered copy must be uploaded to the bucket during drain"
    );
}

/// Regression test for `k8s_rolling_churn` nightly #48 `drain_wedge` + review `rev_rbwE6rrpJb4G0rDz`
/// finding #1 (Side A: fence wins):
/// when a draining host holds an unlanded `CopyState::Staged` copy (`Fate::Wait`), `drain_daemon`
/// must fence `<C>head` before removing the staged directory so a delayed conditional `move_cell`
/// fails with `Error::Stale` instead of landing `<C>head` onto a deleted directory.
#[test]
fn drain_removes_unlanded_staged_copy_in_fate_wait() {
    use crate::control::proto::{CellKind, CreateCellRequest};
    use crate::disks::CopyState;
    use bucket_cell::head::handover::{Offer, Target, move_cell};
    use cladefs_core::cell_dir::{HandOver, STAGED};

    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());
    crate::unattended::start(daemon).unwrap();

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    let cell = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let head_before = daemon.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head")
    });
    let old_offer = Offer::of(&head_before).expect("live offer");

    // Stage an unlanded sibling copy directory on disk with `STAGED` matching `head.swaps` and a
    // distinct copy ID so `copies::fate` returns `Fate::Wait`.
    let pool = daemon.disk_pool().expect("disk pool");
    let disk = pool.disks().first().expect("managed disk");
    let staged_copy = head_before.copy.unwrap_or(1).wrapping_add(1).max(1);
    let staged_path = cladefs_core::copies::path(&disk.cells_dir, cell, staged_copy);
    std::fs::create_dir_all(&staged_path).unwrap();
    std::fs::write(staged_path.join(local_cell::DESCRIPTION), b"staged").unwrap();
    let said = HandOver {
        plan: [0x33; 32],
        swaps: Some(head_before.swaps),
        target: 0,
        digest: [0x44; 32],
    };
    said.write_on(daemon.host.local(), &staged_path, STAGED).unwrap();
    pool.set(cell, &staged_path, CopyState::Staged);
    daemon.host.local().count_handing_over(&staged_path, cell);

    // Hold a delayed conditional `move_cell` targeting `staged_copy` right before its PUT so it
    // tries to land after `drain_daemon` fences and deletes `staged_path`.
    let (move_entered, release_move) = pause_failpoint("handover::move");
    let bucket_for_move = crate::storage::daemon_bucket_on(daemon).unwrap();
    let delayed_move = runtime.spawn(async move {
        move_cell(
            &*bucket_for_move,
            cell,
            &old_offer,
            Target { holder: head_before.holder, token: head_before.token, copy: staged_copy },
        )
        .await
    });
    move_entered
        .recv_timeout(HEALED_WITHIN)
        .expect("delayed move_cell did not reach handover::move");

    let drained = daemon.block_on(crate::drain::drain_daemon(daemon, Duration::from_secs(5)));
    assert_eq!(
        drained,
        Ok(()),
        "drain must fence and remove an unlanded Staged copy in Fate::Wait instead of spinning"
    );
    assert!(
        !staged_path.exists(),
        "unlanded staged directory {} must be removed on drain after fencing",
        staged_path.display()
    );

    // Release the delayed `move_cell` and prove the drain fence rejected it with `Error::Stale`
    // and left `<C>head` pointing to the original source copy.
    drop(release_move);
    fail::remove("handover::move");
    let move_res = runtime.block_on(delayed_move).unwrap();
    assert!(
        matches!(move_res, Err(bucket_cell::Error::Stale)),
        "delayed move_cell targeting removed staged copy must fail as Stale, got {move_res:?}"
    );
    let head_after = runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head")
    });
    assert!(head_after.swaps > head_before.swaps, "drain fence must bump head.swaps");
    assert_eq!(
        head_after.copy, head_before.copy,
        "head must still name the source copy, never the deleted staged copy"
    );
}

/// Regression test for review `rev_rbwE6rrpJb4G0rDz` finding #1 (Side B: late move wins):
/// if a delayed `move_cell` targeting a `Fate::Wait` staged copy lands on `<C>head` before the
/// drain fence writes, `drain_daemon` must keep the staged directory, unmark `STAGED`, upload its
/// local-only commits to the bucket, and exit cleanly.
#[test]
fn drain_uploads_staged_copy_when_late_move_wins_before_fence() {
    use crate::control::proto::{CellKind, CreateCellRequest};
    use crate::disks::CopyState;
    use bucket_cell::head::handover::{Offer, Target, move_cell};
    use cladefs_core::cell_dir::{HandOver, STAGED};

    let bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());
    crate::unattended::start(daemon).unwrap();
    daemon.default_upload_interval.set(Duration::from_secs(3600)).unwrap();

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    let cell = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let source_path = daemon.cell_path(cell).expect("created cell must be in the disk pool");

    // Write commit 1 (uploaded) and commit 2 (local-only while `upload::gather` is paused).
    let vm_sock = dir.path().join("vms.sock");
    let listener = UnixListener::bind(&vm_sock).unwrap();
    std::thread::spawn(move || crate::server::serve(listener));
    let guest = Arc::new(CellClient::connect_cell(&vm_sock, cell).unwrap());
    let ext1 = ExtentId { cell: guest.cell(), sequence: 1 };
    let ext2 = ExtentId { cell: guest.cell(), sequence: 2 };
    write(&guest, ext1, 0, &pattern(7, BLOCK)).unwrap();
    guest.commit(None).unwrap();

    fail::cfg("upload::gather", "return").unwrap();
    let expected = pattern(9, BLOCK);
    write(&guest, ext2, 0, &expected).unwrap();
    guest.commit_ordered(None).unwrap();
    drop(guest);
    assert!(
        eventually(HEALED_WITHIN, Poll::Sleep(10), || daemon.connections_work.count() == 0),
        "guest connection did not close"
    );
    daemon.block_on(crate::cells::close_all_kept(daemon));

    let head_before = runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head")
    });
    let old_offer = Offer::of(&head_before).expect("live offer");

    // Copy the closed cell directory into a staged target copy and remove the local source copy
    // without touching `<C>head`, reproducing a target host holding only the staged directory.
    let pool = daemon.disk_pool().expect("disk pool");
    let disk = pool.disks().first().expect("managed disk");
    let staged_copy = head_before.copy.unwrap_or(1).wrapping_add(1).max(1);
    let staged_path = cladefs_core::copies::path(&disk.cells_dir, cell, staged_copy);
    copy_dir_recursive(&source_path, &staged_path);
    daemon.block_on(crate::copies::remove(daemon, pool, cell, &source_path)).unwrap();
    let said = HandOver {
        plan: [0x55; 32],
        swaps: Some(head_before.swaps),
        target: 0,
        digest: [0x66; 32],
    };
    said.write_on(daemon.host.local(), &staged_path, STAGED).unwrap();
    pool.set(cell, &staged_path, CopyState::Staged);
    daemon.host.local().count_handing_over(&staged_path, cell);
    fail::remove("upload::gather");
    assert_eq!(
        bucket.read_extent(daemon, cell, ext2, BLOCK as u64),
        None,
        "commit 2 must be local-only in staged_path before drain"
    );

    // Pause drain's fence inside `handover::withdraw`, land `move_cell` onto `staged_copy`, then
    // release the fence so drain observes the head moved, keeps `staged_path`, unmarks `STAGED`,
    // and uploads commit 2.
    let (withdraw_entered, release_withdraw) = pause_failpoint("handover::withdraw");
    let drain = daemon.spawn(crate::drain::drain_daemon(daemon, Duration::from_secs(5)));
    withdraw_entered
        .recv_timeout(HEALED_WITHIN)
        .expect("drain must attempt handover::withdraw fence before deleting staged copy");

    runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        move_cell(
            &*b,
            cell,
            &old_offer,
            Target { holder: head_before.holder, token: head_before.token, copy: staged_copy },
        )
        .await
        .expect("delayed move_cell must land while fence is paused");
    });

    drop(release_withdraw);
    fail::remove("handover::withdraw");
    let drained = daemon.block_on(drain).unwrap();
    assert_eq!(
        drained,
        Ok(()),
        "drain must keep, unmark, and upload staged copy when a late move wins before the fence"
    );
    assert!(staged_path.exists(), "staged copy that won ownership must not be deleted");
    assert!(!staged_path.join(STAGED).exists(), "STAGED marker must be removed once owned");
    assert_eq!(
        bucket.read_extent(daemon, cell, ext2, BLOCK as u64),
        Some(expected),
        "local-only commit 2 payload in the promoted staged copy must be uploaded during drain"
    );
}

/// Regression test for review `rev_rbwE6rrpJb4G0rDz` finding #4 and `rev_N1WUS_L8SZnuc5HN`
/// finding #1:
/// a corrupt `OFFERED` marker missing `swaps` or ahead of `head.swaps` must fail closed with
/// `Errno::EIO` and leave `OFFERED` intact in both `copies::sweep` and direct `copies::reclaim`
/// rather than clearing it without fencing `<C>head`.
#[test]
fn sweep_rejects_offered_marker_without_swaps() {
    use crate::control::proto::{CellKind, CreateCellRequest};
    use crate::disks::CopyState;
    use cladefs_core::cell_dir::{HandOver, OFFERED};

    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    let cell = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let path = daemon.cell_path(cell).expect("created cell must be in the disk pool");
    let head = runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head")
    });

    let corrupt = HandOver { plan: [0x77; 32], swaps: None, target: 0, digest: [0x88; 32] };
    let pool = daemon.disk_pool().expect("disk pool");
    pool.set(cell, &path, CopyState::Offered);
    corrupt.write_on(daemon.host.local(), &path, OFFERED).unwrap();

    let res = daemon.block_on(crate::copies::sweep(daemon, cell));
    assert_eq!(res, Err(Errno::EIO), "corrupt OFFERED marker missing swaps must fail with EIO");
    assert!(path.join(OFFERED).exists(), "corrupt OFFERED marker must not be removed unfenced");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Offered));

    // Also verify a marker with `swaps` ahead of `head.swaps` is rejected by both `sweep` and
    // direct `reclaim` (`take_back`), never clearing `OFFERED` unfenced.
    let ahead = HandOver {
        plan: [0x77; 32],
        swaps: Some(head.swaps.saturating_add(1)),
        target: 0,
        digest: [0x88; 32],
    };
    ahead.write_on(daemon.host.local(), &path, OFFERED).unwrap();

    let sweep_ahead = daemon.block_on(crate::copies::sweep(daemon, cell));
    assert_eq!(
        sweep_ahead,
        Err(Errno::EIO),
        "OFFERED marker with swaps ahead of head must fail sweep with EIO"
    );
    assert!(path.join(OFFERED).exists(), "ahead OFFERED marker must remain after sweep");

    let reclaim_ahead = daemon.block_on(crate::copies::reclaim(daemon, &path));
    assert_eq!(
        reclaim_ahead,
        Err(Errno::EIO),
        "OFFERED marker with swaps ahead of head must fail direct reclaim with EIO"
    );
    assert!(path.join(OFFERED).exists(), "ahead OFFERED marker must remain after reclaim");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Offered));
}

/// Another host of the daemon's bucket, as one a cell moves to once its own is lost: all it has of
/// the cell is what the bucket has.
struct OtherHost {
    daemon: Arc<crate::Daemon>,
    dir: tempfile::TempDir,
    taken: u64,
}

impl OtherHost {
    fn new() -> Self {
        let daemon = crate::Daemon::new();
        let bucket = crate::storage::daemon_bucket_on(crate::Daemon::process()).unwrap();
        crate::storage::use_bucket_on(&daemon, bucket);
        Self { daemon, dir: super::isolated_test_dir(), taken: 0 }
    }

    /// The first page of `slot` of the disk `cell` as of its version `version`.
    fn page_of_version(&self, cell: CellId, version: u64, slot: usize) -> Vec<u8> {
        let reader =
            self.daemon.block_on(crate::cells::pin_version(&self.daemon, (cell, version))).unwrap();
        let (image, _) = crate::disk_image::open_version(reader, None).unwrap();
        let mut page = vec![0; super::page_size() as usize];
        image.read((slot * SLOT) as u64, &mut page).unwrap();
        page
    }

    /// The first page of `slot` of the disk `cell`, which this host takes from the one that has it.
    fn page_once_taken(&mut self, cell: CellId, slot: usize) -> Vec<u8> {
        self.taken += 1;
        let path = self.dir.path().join(format!("taken-{}", self.taken));
        let version = self.daemon.block_on(async {
            crate::cells::create_with_wal(
                &self.daemon,
                path.clone(),
                (SLOTS * SLOT) as u64,
                cladefs_core::CellOf::Taken(cell),
                (Some(2), bucket_cell::cell::Kind::Disk, None, false),
                bucket_cell::layout::Fsync::Ordered,
                false,
            )
            .await
            .unwrap();
            crate::cells::make_version(&self.daemon, path, None).await.unwrap()
        });
        self.page_of_version(cell, version, slot)
    }
}

fn cell_of(disk: &Disk) -> CellId {
    CellId { tenant: 0, id: disk.cell() }
}

/// How many of its tries a test that waits for a race with nothing to hold it open makes.
const RACES: u64 = 100;

/// Board 20313: `SyncCell` returns once every commit of a cell, as of the call, is uploaded: one a
/// VM's guest was answered for too, its `fsync`, which the daemon may have queued yet. The cell's
/// host lost as it returns, the next has the commit. `settles` is how long after the `fsync` the
/// cell is synced.
fn synced_disks_outlive_their_host(settles: Duration) {
    host();
    let mut next = OtherHost::new();
    let (mut lost, mut refused) = (Vec::new(), Vec::new());
    for race in 0..RACES {
        let dir = super::isolated_test_dir();
        let mut disk = Disk::new(dir.path(), 64 << 20);
        disk.write_page(1, 1);
        disk.uploaded().unwrap();
        disk.write_page(1, 1000 + race);
        disk.ordered_page(1).unwrap();
        std::thread::sleep(settles);
        let daemon = crate::Daemon::process();
        let synced = daemon.block_on(crate::cells::sync(daemon, disk.path.clone()));
        match synced {
            Err(errno) => refused.push(errno),
            Ok(()) => {
                let page = next.page_once_taken(cell_of(&disk), 1);
                if page != page_of(1000 + race) {
                    assert!(page == page_of(1), "race {race}: neither commit's page");
                    lost.push(race);
                }
            }
        }
        // Its cell is the other host's now: how its VM ends is not what is tested.
        let _ = disk.ended_with();
    }
    eprintln!("SyncCell after {settles:?}: {} of {RACES} lost, refused {refused:?}", lost.len());
    assert_eq!(refused, [], "SyncCell of a cell nothing is wrong with");
    assert!(
        lost.is_empty(),
        "SyncCell returned without an fsync the guest was told is done, {} of {RACES} times: the \
         next host reads the page as of the fsync before",
        lost.len()
    );
}

#[test]
fn f_disk_fsync_then_sync_cell_outlives_its_host() {
    synced_disks_outlive_their_host(Duration::ZERO);
}

/// The control: the queue had time to reach the cell.
#[test]
fn f_disk_fsync_settled_then_sync_cell_outlives_its_host() {
    synced_disks_outlive_their_host(Duration::from_millis(200));
}

/// Board 20313: a version made once a guest's `fsync` was answered has what it committed. One refused
/// (`EBUSY`) has nothing wrong with it: [`f_disk_make_version_is_not_refused_at_rest`].
fn versions_have_the_fsyncs_before_them(settles: Duration) {
    host();
    let next = OtherHost::new();
    let dir = super::isolated_test_dir();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    disk.write_page(1, 1);
    disk.uploaded().unwrap();
    let (mut lacking, mut refused) = (Vec::new(), Vec::new());
    for race in 0..RACES {
        disk.write_page(1, 1000 + race);
        disk.ordered_page(1).unwrap();
        std::thread::sleep(settles);
        let daemon = crate::Daemon::process();
        match daemon.block_on(crate::cells::make_version(daemon, disk.path.clone(), None)) {
            Err(err) => refused.push(err.errno),
            Ok(version) => {
                if next.page_of_version(cell_of(&disk), version, 1) != page_of(1000 + race) {
                    lacking.push(race);
                }
            }
        }
    }
    eprintln!(
        "MakeVersion after {settles:?}: {} of {RACES} lack it, refused {refused:?}",
        lacking.len()
    );
    disk.finish();
    assert!(refused.iter().all(|errno| *errno == Errno::EBUSY), "{refused:?}");
    assert!(refused.len() < RACES as usize / 2, "hardly a version made: {refused:?}");
    assert!(
        lacking.is_empty(),
        "a version made after an fsync the guest was told is done lacks it, {} of {RACES} times",
        lacking.len()
    );
}

#[test]
fn f_disk_fsync_then_make_version_has_it() {
    versions_have_the_fsyncs_before_them(Duration::ZERO);
}

/// The control: the queue had time to reach the cell.
#[test]
fn f_disk_fsync_settled_then_make_version_has_it() {
    versions_have_the_fsyncs_before_them(Duration::from_millis(200));
}

/// A version of a disk whose guest asks nothing of it is made, if not at once: its image may free
/// extents after a commit of its, which no commit of the cell has yet (`commit_image_frees`), and
/// nothing but the guest's next commit would.
#[test]
fn f_disk_make_version_is_not_refused_at_rest() {
    const RESTS: Duration = Duration::from_secs(3);
    host();
    let dir = super::isolated_test_dir();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    let daemon = crate::Daemon::process();
    let (mut refused, mut stuck) = (0, Vec::new());
    for commit in 0..2 * RACES {
        disk.write_page(1, commit);
        disk.ordered_page(1).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let version =
            || daemon.block_on(crate::cells::make_version(daemon, disk.path.clone(), None));
        let Err(first) = version() else { continue };
        refused += 1;
        let deadline = Instant::now() + RESTS;
        let mut last = Err(first);
        while last.is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            last = version();
        }
        if let Err(err) = last {
            stuck.push((commit, err.errno));
        }
    }
    eprintln!("MakeVersion at rest: refused {refused} times, for {RESTS:?} on: {stuck:?}");
    disk.finish();
    assert!(
        stuck.is_empty(),
        "MakeVersion of a disk nobody writes refused for {RESTS:?}, after these of {} commits: \
         {stuck:?}",
        2 * RACES
    );
}

/// Board 20313, with no race to win: as the daemon's flush pool is held by other disks, a guest's
/// commit, answered, waits in its disk's queue. Asked for a sync or a version then, the daemon waits
/// for it: it never says that it is done without the commit.
fn a_held_flush_is_waited_for(
    what: &str,
    ask: impl FnOnce(&Arc<crate::Daemon>, PathBuf) -> Result<Option<u64>, Errno> + Send + 'static,
) {
    host();
    let mut next = OtherHost::new();
    let dir = super::isolated_test_dir();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    disk.write_page(1, 1);
    disk.uploaded().unwrap();
    let held = crate::memory_backend::hold_flush_pool();
    disk.write_page(1, 2);
    disk.ordered_page(1).unwrap();
    let path = disk.path.clone();
    let (answer, answered) = std::sync::mpsc::channel();
    let asking = std::thread::spawn(move || {
        // Unheard if the test failed meanwhile.
        let _ = answer.send(ask(crate::Daemon::process(), path));
    });
    // Waiting for the pool, as it should; or answered without the commit, which is looked for below.
    let early = answered.recv_timeout(Duration::from_secs(5)).ok();
    let was_early = early.is_some();
    if was_early {
        eprintln!("{what} answered {early:?} with the guest's commit held in its disk's queue");
    }
    let mut look = |asked: Result<Option<u64>, Errno>| match asked {
        Err(errno) => panic!("{what} refused: {errno}"),
        Ok(Some(version)) => next.page_of_version(cell_of(&disk), version, 1),
        Ok(None) => next.page_once_taken(cell_of(&disk), 1),
    };
    let page = match early {
        Some(asked) => {
            let page = look(asked);
            // The disk hangs up once its queue is empty.
            drop(held);
            page
        }
        None => {
            drop(held);
            look(answered.recv_timeout(UPLOADED_WITHIN).expect("never answered once it is flushed"))
        }
    };
    asking.join().unwrap();
    // Its cell may be the other host's now.
    let _ = disk.ended_with();
    assert!(
        page == page_of(2),
        "{what} succeeded without the fsync its guest was told is done: another host reads the \
         page as of the fsync before"
    );
    assert!(!was_early);
}

#[test]
fn f_disk_sync_cell_waits_for_a_held_flush() {
    a_held_flush_is_waited_for("SyncCell", |daemon, path| {
        daemon.block_on(crate::cells::sync(daemon, path)).map(|()| None)
    });
}

#[test]
fn f_disk_make_version_waits_for_a_held_flush() {
    a_held_flush_is_waited_for("MakeVersion", |daemon, path| {
        daemon
            .block_on(crate::cells::make_version(daemon, path, None))
            .map(Some)
            .map_err(|err| err.errno)
    });
}

/// A guest that never stops writing and committing keeps neither a sync nor a version from being
/// made, nor does either get in the way of its commits: each version has the last `fsync` answered
/// before it was asked for, and the image each commit left whole. One made as a commit is under way
/// may be refused (`EBUSY`).
#[test]
fn f_disk_syncs_and_versions_keep_up_with_a_busy_guest() {
    const ASKED: usize = 60;
    host();
    let next = OtherHost::new();
    let dir = super::isolated_test_dir();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    disk.write_page(1, 0);
    disk.uploaded().unwrap();
    let (cell, path) = (cell_of(&disk), disk.path.clone());
    // The number of the last commit answered, which its page is of.
    let answered = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guest = std::thread::spawn({
        let (answered, stop) = (Arc::clone(&answered), Arc::clone(&stop));
        move || {
            let mut commit = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                commit += 1;
                disk.write_page(1, commit);
                disk.ordered_page(1).unwrap();
                answered.store(commit, std::sync::atomic::Ordering::SeqCst);
            }
            (disk, commit)
        }
    });
    let daemon = crate::Daemon::process();
    let (mut made, mut refused) = (Vec::new(), 0);
    for _ in 0..ASKED {
        let synced = path.clone();
        super::within(UPLOADED_WITHIN, move || {
            let daemon = crate::Daemon::process();
            daemon.block_on(crate::cells::sync(daemon, synced))
        })
        .expect("a sync never caught up with the guest")
        .unwrap();
        let before = answered.load(std::sync::atomic::Ordering::SeqCst);
        match daemon.block_on(crate::cells::make_version(daemon, path.clone(), None)) {
            Ok(version) => {
                made.push((version, before, answered.load(std::sync::atomic::Ordering::SeqCst)))
            }
            Err(err) => {
                assert_eq!(err.errno, Errno::EBUSY);
                refused += 1;
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let (disk, commits) = guest.join().expect("a commit of the guest's failed");
    eprintln!("{} versions, {refused} refused, of {commits} commits", made.len());
    assert!(!made.is_empty(), "no version made of a disk under load");
    for (version, before, after) in made {
        let page = next.page_of_version(cell, version, 1);
        // One more may have been committed, and not answered yet.
        assert!(
            (before..=after + 1).any(|commit| page == page_of(commit)),
            "version {version:x} has no commit of {before} to {}",
            after + 1
        );
    }
    disk.finish();
}

/// What asks nothing of a disk's state as of now doesn't wait for its queue, which may be stuck, or
/// its disk failed: no longer sharing a version, and dropping it. And a version asked for then is
/// given up with its caller, leaving nothing behind that waits.
#[test]
fn f_disk_versions_are_unshared_and_dropped_with_a_flush_held() {
    host();
    let dir = super::isolated_test_dir();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    disk.write_page(1, 1);
    disk.uploaded().unwrap();
    let (daemon, path) = (crate::Daemon::process(), disk.path.clone());
    let version = daemon.block_on(crate::cells::make_version(daemon, path.clone(), None)).unwrap();
    daemon.block_on(crate::cells::share_version(daemon, path.clone(), version, true)).unwrap();
    let held = crate::memory_backend::hold_flush_pool();
    disk.write_page(1, 2);
    disk.ordered_page(1).unwrap();
    daemon.block_on(async {
        for keep_last in [None, Some(6)] {
            let (cancel, cancelled) = futures::channel::oneshot::channel::<()>();
            let path = path.clone();
            let call = tokio::spawn(cladefs_core::caller::with_cancel(cancelled, async move {
                crate::cells::make_version(crate::Daemon::process(), path, keep_last).await
            }));
            let waits = async {
                while daemon.memory_backends.flush_waiters() == 0 {
                    assert!(!call.is_finished(), "a version made without the commit held");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(ANSWERED_WITHIN, waits).await.expect("never waits for the disk");
            drop(cancel);
            let given_up = tokio::time::timeout(ANSWERED_WITHIN, call).await;
            let given_up = given_up.expect("waits on, its caller gone").unwrap();
            assert_eq!(given_up.unwrap_err().errno, Errno::ECONNABORTED);
            // What the call left to a task of its own, `keep_last` given, ends after it.
            let left = tokio::time::timeout(ANSWERED_WITHIN, daemon.cleanup_work.done()).await;
            left.expect("work of a call given up is left");
            assert_eq!(daemon.memory_backends.flush_waiters(), 0, "left behind");
        }
        let asked = async {
            crate::cells::share_version(daemon, path.clone(), version, false).await.unwrap();
            crate::cells::drop_versions(daemon, path.clone(), [version].into()).await.unwrap();
            crate::cells::versions(daemon, path.clone()).await.unwrap()
        };
        let left = tokio::time::timeout(ANSWERED_WITHIN, asked).await.expect("waits for the disk");
        assert!(left.is_empty(), "{left:?}");
    });
    drop(held);
    disk.finish();
}

/// What its VM process freed of a disk's cell itself, and didn't commit, a version isn't made over by
/// committing it: the image's root may name it still.
#[test]
fn f_disk_make_version_commits_no_free_of_its_vm_process() {
    host();
    let dir = super::isolated_test_dir();
    let mut disk = Disk::new(dir.path(), 64 << 20);
    disk.write_page(1, 1);
    disk.uploaded().unwrap();
    let daemon = crate::Daemon::process();
    let version = || daemon.block_on(crate::cells::make_version(daemon, disk.path.clone(), None));
    version().unwrap();
    let open = (daemon.table.instances().into_iter())
        .find_map(|(_, open)| (open.cell().id == disk.cell()).then_some(open))
        .expect("the daemon has the cell open");
    let (extent, _) = open.local().extents().unwrap()[0];
    disk.free(extent).unwrap();
    assert_eq!(version().map_err(|err| err.errno), Err(Errno::EBUSY));
    assert!(!open.local().at_rest().unwrap(), "the free was committed");
    drop(open);
    // Its image may lack what it freed: how the VM ends is not what is tested.
    let _ = disk.ended_with();
}

/// Has the daemon's `Fsync::Wal` cells go by its own peer service, over gRPC, which knows of no
/// other host: there is no backup peer to be had, and the bucket makes each commit durable. Before
/// any cell opens.
fn without_peers(dir: &Path) {
    let daemon = crate::Daemon::process();
    let parts = dir.join("parts");
    std::fs::create_dir(&parts).unwrap();
    daemon.configure_part_cache(&[parts], crate::storage::DEFAULT_PART_CACHE_BYTES).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    daemon
        .block_on(crate::peers::start_on(daemon, &address, listener, Vec::<String>::new()))
        .unwrap();
}

const WAL: How = How { fsync: bucket_cell::layout::Fsync::Wal, slots: SLOTS, queue: false };

/// What the VM process or its guest asks of a disk whose `fsync` waits.
#[derive(Clone, Copy, Debug)]
enum Asks {
    Nothing,
    /// Of the daemon, by the control plane.
    SyncCell,
}

/// A `Wal` disk's `fsync`, asked on its commit virtqueue as a guest's driver does, waits for the
/// bucket, as there is no backup peer: out of reach for `outage`, in which the VM `asks` something
/// else of the disk. The VM runs on, and its `fsync` is answered once the bucket is back.
fn a_vm_outlives_a_bucket_outage(outage: Duration, asks: Asks) {
    let bucket = Bucket::host();
    let dir = super::isolated_test_dir();
    without_peers(dir.path());
    let how = How { slots: SLOTS / 2, queue: true, ..WAL };
    let mut disk = Disk::new_as(dir.path(), 64 << 20, how);
    let mut queue = disk.queue();
    disk.write_page(0, 1);
    let first = queue.commit_page(0);
    assert_eq!(queue.answered(first, ANSWERED_WITHIN), Some(Ok(())), "with the bucket in reach");
    bucket.proxy.set_mode(Mode::BlackHole);
    let began = Instant::now();
    disk.write_page(1, 2);
    let waiting = queue.commit_page(1);
    assert_eq!(queue.answered(waiting, Duration::from_secs(2)), None, "with the bucket away");
    let path = disk.path.clone();
    let asking = std::thread::spawn(move || {
        let answer = match asks {
            Asks::Nothing => Ok(()),
            Asks::SyncCell => {
                let daemon = crate::Daemon::process();
                daemon.block_on(crate::cells::sync(daemon, path))
            }
        };
        (disk, answer, began.elapsed())
    });
    std::thread::sleep(outage.saturating_sub(began.elapsed()));
    let meanwhile = queue.answer(waiting);
    bucket.proxy.set_mode(Mode::Serve);
    let answered = queue.answered(waiting, UPLOADED_WITHIN);
    let (disk, answer, after) =
        super::within(UPLOADED_WITHIN, move || asking.join().unwrap()).expect("never answered");
    let vm_ended = disk.vm_ended();
    eprintln!(
        "{asks:?} in an outage of {outage:?}: answered {answer:?} after {after:?}; the fsync \
         {meanwhile:?} before the bucket was back, {answered:?} after; the VM's memory backend \
         ended: {vm_ended}"
    );
    let ended = disk.ended_with();
    assert!(
        !vm_ended && answered == Some(Ok(())) && answer == Ok(()),
        "{asks:?} while an fsync waited out {outage:?} of bucket outage: the VM's memory backend \
         ended: {vm_ended}, with {ended:?}; the fsync was answered {answered:?}"
    );
}

/// Past what the daemon's memory backend waits for its commit queue's worker (`ANSWER`, 30 s).
const LONG_OUTAGE: Duration = Duration::from_secs(40);

/// `SyncCell` waits out the outage alone: waiting for the commit queue's worker too, as a discard
/// does, would end the VM.
#[test]
fn f_disk_vm_outlives_an_outage_it_is_synced_in() {
    a_vm_outlives_a_bucket_outage(LONG_OUTAGE, Asks::SyncCell);
}

/// The control: the same outage with nothing else asked.
#[test]
fn f_disk_vm_outlives_an_outage_it_asks_nothing_in() {
    a_vm_outlives_a_bucket_outage(LONG_OUTAGE, Asks::Nothing);
}

/// Regression test for `ci-f6af6b4c` (`20270101203545`, `20270101204654`):
/// offering a directory that still carries `STAGED` (e.g. after `copies::settle` returned `path`
/// on `EBUSY` while a background sweep held it without `target::taking` and then failed a head
/// read), or unmarking/reclaiming/sweeping a directory carrying both `OFFERED` and `STAGED`, must
/// never leave `STAGED` on disk once the directory transitions to `CopyState::Offered`, `Cell`,
/// or `Left`. Leaving `STAGED` behind under `CopyState::Cell` hid the copy from
/// `pool.unsettled()` and caused `Opening` (`unattended` uploads and opens) to loop on `EBUSY`.
#[test]
fn handover_offer_and_sweep_clear_lingering_staged_marker() {
    use crate::control::proto::{
        CellHandover, CellKind, CreateCellRequest, HandoverCell, SyncCellRequest,
    };
    use crate::disks::CopyState;
    use bucket_cell::head::handover::{Offer, Target, move_cell, withdraw};
    use cladefs_core::cell_dir::{HandOver, OFFERED, STAGED};

    let _bucket = Bucket::host();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, runtime, mut client) = controlled(dir.path());

    let created = runtime
        .block_on(client.create_cell(CreateCellRequest {
            capacity: 4 << 20,
            kind: CellKind::Disk as i32,
            ..Default::default()
        }))
        .unwrap()
        .into_inner();
    let cell = cladefs_core::CellId { tenant: created.tenant, id: created.cell };
    let path = daemon.cell_path(cell).expect("created cell must be in the disk pool");
    let pool = daemon.disk_pool().expect("disk pool");

    let head_now = || {
        runtime.block_on(async {
            let b = crate::storage::daemon_bucket_on(daemon).unwrap();
            bucket_cell::head::get_record(&*b, cell).await.unwrap().expect("live head")
        })
    };

    // 1. Offering a live directory that is still `CopyState::Staged` with `STAGED` on disk must
    //    remove `STAGED` before marking `OFFERED`, and reclaiming must leave `Cell` openable.
    let head = head_now();
    let stale_staged = HandOver {
        plan: [0x11; 32],
        swaps: Some(head.swaps.saturating_sub(1)),
        target: 0,
        digest: [0x22; 32],
    };
    pool.set(cell, &path, CopyState::Staged);
    stale_staged.write_on(daemon.host.local(), &path, STAGED).unwrap();
    let plan = CellHandover {
        tenant: cell.tenant,
        secret: vec![0x33; 32],
        cells: vec![HandoverCell {
            cell: cell.id,
            source_token: head.token,
            target_token: head.token.saturating_add(1),
            ..Default::default()
        }],
    };
    daemon
        .block_on(crate::migration::handover::offer_path(daemon, &plan, &path))
        .expect("offering a landed staged copy must succeed");
    assert!(
        !path.join(STAGED).exists(),
        "offer must clear lingering STAGED before writing OFFERED"
    );
    assert!(path.join(OFFERED).exists(), "offer must write OFFERED");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Offered));

    daemon
        .block_on(crate::copies::reclaim(daemon, &path))
        .expect("reclaiming offered copy must succeed");
    assert!(!path.join(OFFERED).exists());
    assert!(!path.join(STAGED).exists());
    assert_eq!(pool.state(cell, &path), Some(CopyState::Cell));

    // 2. Defense in depth: if both `OFFERED` and `STAGED` coexist on disk, `copies::reclaim`
    //    (`unmark(OFFERED)`) must remove `STAGED` *before* `OFFERED` so a failure unlinking
    //    `STAGED` leaves `OFFERED` intact for retry, and retrying once the fault clears removes
    //    both so the cell does not fail opens/syncs with `EBUSY`.
    let head = head_now();
    let offered =
        HandOver { plan: [0x44; 32], swaps: Some(head.swaps), target: 0, digest: [0x55; 32] };
    pool.set(cell, &path, CopyState::Offered);
    // Block `unlink(STAGED)` by placing a directory at `STAGED` (returns `EISDIR` -> `Errno::EIO`).
    host_fs::create_dir(path.join(STAGED)).unwrap();
    offered.write_on(daemon.host.local(), &path, OFFERED).unwrap();
    let failed_reclaim = daemon.block_on(crate::copies::reclaim(daemon, &path));
    assert_eq!(
        failed_reclaim,
        Err(Errno::EIO),
        "reclaim must fail with EIO when removing STAGED fails"
    );
    assert!(
        path.join(OFFERED).exists(),
        "OFFERED must remain on disk if removing STAGED fails first"
    );
    assert_eq!(pool.state(cell, &path), Some(CopyState::Offered));

    // Clear the fault (replace the directory with a normal `STAGED` file) and retry: note the
    // first `reclaim` already withdrew `<C>head.swaps` (`head.swaps > offered.swaps`), so the
    // retry re-reads `OFFERED` and removes both markers cleanly.
    host_fs::remove_dir(path.join(STAGED)).unwrap();
    stale_staged.write_on(daemon.host.local(), &path, STAGED).unwrap();
    daemon
        .block_on(crate::copies::reclaim(daemon, &path))
        .expect("reclaim with coexisting OFFERED + STAGED must succeed on retry");
    assert!(!path.join(OFFERED).exists(), "reclaim must remove OFFERED");
    assert!(!path.join(STAGED).exists(), "reclaim must also remove lingering STAGED");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Cell));
    runtime
        .block_on(client.sync_cell(SyncCellRequest { tenant: cell.tenant, cell: cell.id }))
        .expect("cell must remain openable/syncable after reclaim without EBUSY");

    // 3. `copies::reclaim` when `OFFERED` is missing on disk (interrupted offer mark) must still
    //    clear any lingering `STAGED` before resetting to `CopyState::Cell`.
    pool.set(cell, &path, CopyState::Offered);
    stale_staged.write_on(daemon.host.local(), &path, STAGED).unwrap();
    daemon
        .block_on(crate::copies::reclaim(daemon, &path))
        .expect("reclaim without OFFERED file must succeed");
    assert!(!path.join(STAGED).exists(), "reclaim fallback must remove lingering STAGED");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Cell));

    // 4. `copies::sweep` on `Fate::Cell` clears lingering `STAGED` both while the offer still
    //    stands and once the offer has expired (`head.swaps > offered.swaps`).
    let head = head_now();
    let standing =
        HandOver { plan: [0x66; 32], swaps: Some(head.swaps), target: 0, digest: [0x77; 32] };
    pool.set(cell, &path, CopyState::Offered);
    stale_staged.write_on(daemon.host.local(), &path, STAGED).unwrap();
    standing.write_on(daemon.host.local(), &path, OFFERED).unwrap();
    daemon.block_on(crate::copies::sweep(daemon, cell)).expect("standing-offer sweep must succeed");
    assert!(path.join(OFFERED).exists(), "standing offer must stay offered");
    assert!(!path.join(STAGED).exists(), "standing-offer sweep must clear lingering STAGED");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Offered));

    // Withdraw the offer on `<C>head` so `head.swaps > standing.swaps`, re-plant `STAGED`, and
    // verify `copies::sweep` clears both `STAGED` and `OFFERED`.
    let offer = Offer::of(&head).expect("live offer");
    runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        withdraw(&*b, cell, &offer).await.unwrap();
    });
    stale_staged.write_on(daemon.host.local(), &path, STAGED).unwrap();
    daemon.block_on(crate::copies::sweep(daemon, cell)).expect("expired-offer sweep must succeed");
    assert!(!path.join(OFFERED).exists(), "expired-offer sweep must remove OFFERED");
    assert!(!path.join(STAGED).exists(), "expired-offer sweep must remove lingering STAGED");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Cell));

    // 5. `copies::sweep` on `Fate::Left` (persistent cell moved to another copy) must remove any
    //    lingering `STAGED` before transitioning to `CopyState::Left`.
    let head = head_now();
    let old_offer = Offer::of(&head).expect("live offer");
    let moved_copy = head.copy.unwrap_or(1).wrapping_add(100).max(1);
    runtime.block_on(async {
        let b = crate::storage::daemon_bucket_on(daemon).unwrap();
        move_cell(
            &*b,
            cell,
            &old_offer,
            Target {
                holder: head.holder.wrapping_add(1),
                token: head.token.saturating_add(1),
                copy: moved_copy,
            },
        )
        .await
        .expect("moving persistent head to another copy");
    });
    pool.set(cell, &path, CopyState::Offered);
    stale_staged.write_on(daemon.host.local(), &path, STAGED).unwrap();
    standing.write_on(daemon.host.local(), &path, OFFERED).unwrap();
    daemon.block_on(crate::copies::sweep(daemon, cell)).expect("left-copy sweep must succeed");
    assert_eq!(pool.state(cell, &path), Some(CopyState::Left));
    assert!(!path.join(STAGED).exists(), "Fate::Left sweep must remove lingering STAGED");
}

/// Each read of a file's bytes failing with `errno`.
fn failing_reads(errno: i32) -> Rule {
    let calls = fault_injection::syscalls::read_calls();
    Rule::new(calls.into_iter().map(|call| (call, vec![errno]))).threads(the_daemons())
}

/// The sizes of the segments `bucket` holds, by their keys.
fn segment_sizes(bucket: &Bucket) -> BTreeMap<String, u64> {
    let held = bucket.server.bucket("cells");
    let listed = bucket._runtime.block_on(bucket_cell::bucket::list(&*held, "")).unwrap();
    let segments = listed.into_iter().filter(|m| m.key.contains(bucket_cell::layout::SEGMENTS));
    segments.map(|meta| (meta.key, meta.size)).collect()
}

/// A cell's guest writes 128 KiB and commits, then writes and commits as much again, freeing the
/// first if `overwrites`, as a disk's does that writes a block again: one segment, repacked for its
/// upload if half of it is dead. The first read of its framed file for that, its pages in memory
/// evicted as on a host short of it, fails with `errno`, if given; those after it don't. The commit
/// is uploaded all the same, and the next. Returns the size of the object it went in.
///
/// What the test scripts: that the pages are out of memory, and the disk fails, just as the
/// bucket's writer is about to read the segment (`writer::upload`).
fn a_read_for_an_upload_fails_once(overwrites: bool, errno: Option<i32>) -> u64 {
    const LEN: usize = 128 << 10;
    let bucket = Bucket::host();
    // Both commits in one segment, however long apart: what waits for the second closes it.
    let interval = &crate::Daemon::process().default_upload_interval;
    interval.set(Duration::from_secs(3600)).expect("set before any cell is made");
    let rule = failing_reads(errno.unwrap_or(libc::EIO));
    let injector = Injector::install([&rule], fault_injection::seed());
    injector.exempt();
    let mut rig = Rig::start(injector);
    rig.commit().unwrap();
    let before = segment_sizes(&bucket);

    let files = rig.dir.path().join("cell");
    let met = Arc::new(Mutex::new(None));
    let (meets, faults) = (met.clone(), rig.injector.clone());
    fail::cfg_callback("writer::upload", move || {
        let mut met = meets.lock().unwrap();
        if met.is_none() {
            let pages = local_cell::pages::shared();
            host_fs::may_block(|| pages.write_back_all()).unwrap();
            let left = pages.evict_to(0);
            let window = errno.map(|_| faults.fault(rule.clone().under(&files)));
            *met = Some((left, window));
        }
    })
    .unwrap();

    let (first, second) = (rig.extent(), rig.extent());
    let data = |extent: ExtentId| cladefs_core::test_data::noise(extent.sequence, LEN);
    write(&rig.cell, first, 0, &data(first)).unwrap();
    rig.cell.commit_ordered(None).unwrap();
    if overwrites {
        rig.cell.free(first).unwrap();
    } else {
        rig.told.insert(first, data(first));
    }
    write(&rig.cell, second, 0, &data(second)).unwrap();
    let committing = rig.cell.clone();
    let uploading = std::thread::spawn(move || committing.commit(None));
    let came = || {
        met.lock().unwrap().as_ref().is_some_and(|(_, window): &(u64, Option<_>)| {
            let failed = |window: &fault_injection::syscalls::FaultWindow| window.failed().total();
            window.as_ref().is_none_or(|window| failed(window) > 0)
        })
    };
    assert!(eventually(UPLOADED_WITHIN, Poll::Sleep(1), came), "no read of a segment failed");
    let (left, window) = met.lock().unwrap().as_mut().map(|(left, w)| (*left, w.take())).unwrap();
    let failed = window.map(fault_injection::syscalls::FaultWindow::end);
    fail::remove("writer::upload");
    eprintln!(
        "overwritten: {overwrites}, {errno:?}: {left} bytes left in memory, failed {failed:?}"
    );

    let uploaded = super::within(UPLOADED_WITHIN, move || uploading.join().unwrap());
    let size = match uploaded {
        Ok(Ok(())) => {
            rig.told.insert(second, data(second));
            let after = segment_sizes(&bucket);
            let new: Vec<u64> = (after.iter().filter(|(key, _)| !before.contains_key(*key)))
                .map(|(_, size)| *size)
                .collect();
            assert_eq!(new.len(), 1, "one segment, not {new:?}");
            new[0]
        }
        _ => 0,
    };
    let next = super::within(UPLOADED_WITHIN, {
        let (cell, extent) = (rig.cell.clone(), rig.extent());
        move || write(&cell, extent, 0, &written(extent)).and_then(|()| cell.commit(None))
    });
    assert!(
        uploaded == Ok(Ok(())) && next == Ok(Ok(())),
        "the disk works again, but the open cell's uploads ended for good, its segment overwritten: \
         {overwrites}, a read of it failing {failed:?}: the commit waiting for it: {uploaded:?}; \
         the next: {next:?}"
    );
    rig.told_reads_back();
    size
}

/// The reads of a segment repacked for its upload are tried again as any other's are.
#[test]
fn an_overwritten_segment_uploads_though_a_read_of_it_fails_once() {
    a_read_for_an_upload_fails_once(true, Some(libc::EIO));
}

#[test]
fn an_overwritten_segment_uploads_though_a_read_of_it_is_short_of_memory() {
    a_read_for_an_upload_fails_once(true, Some(libc::ENOMEM));
}

/// Its controls: no read fails, and what was written over is not in the object; or a read of a
/// segment that goes as it is fails.
#[test]
fn an_overwritten_segment_is_uploaded_repacked() {
    let size = a_read_for_an_upload_fails_once(true, None);
    assert!((128 << 10..192 << 10).contains(&size), "{size} bytes");
}

#[test]
fn a_whole_segment_uploads_though_a_read_of_it_fails_once() {
    let size = a_read_for_an_upload_fails_once(false, Some(libc::EIO));
    assert!(size >= 256 << 10, "{size} bytes");
}
