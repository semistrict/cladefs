// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a sandbox does, for the VMs of a host held full for hours (`super::soak`): turns of work
//! with idle time between them, now and then long enough that all of its memory goes cold.
//!
//! A turn runs programs of the VM's image, which its host's VMs share in the daemon's cache, over
//! files of its own, on its fork: Python over JSON and SQLite; a C compile and what it made; a git
//! commit; or a file of a mebibyte written, fsynced, and one written before it read back. Each turn
//! uses a third of a heap of [`HEAP`] too, and a turn after a long sleep all of it.
//!
//! Everything a turn reads, it checks against what the VM remembers having written, never against
//! what it reads beside it: all of it names the turn that wrote it and the VM, so that a byte that
//! reclaim, swap or eviction got wrong, a whole page or file as an earlier turn left it, and another
//! VM's all end the guest, and so fail the case. What it remembers is a few hundred bytes of its
//! own, beside the [`HEAP`] that it judges.

use macros::guest;

/// What the host has built the VMs' image of: the programs their turns run.
#[cfg_attr(
    feature = "guest",
    allow(dead_code, reason = "used by the host half of this dual-compiled test")
)]
pub const CONTAINERFILE: &str =
    "FROM alpine:3.22\nRUN apk add --no-cache gcc git musl-dev python3\n";

/// What a turn is, by name. A long sleep's end is a [`WAKE`], the Python turn's work, all of the
/// VM's memory cold: set beside a Python turn after a short pause, what being cold costs.
pub const TURNS: [&str; 5] = ["python", "compile", "git", "files", WAKE];
pub const WAKE: &str = "wake";

/// The longest a VM is idle between turns, in seconds.
pub const LONGEST_SLEEP: u64 = 900;

/// The RAM a VM fills and goes on using, a third of it at each turn.
#[cfg_attr(
    feature = "host",
    allow(dead_code, reason = "used by the guest half of this dual-compiled test")
)]
const HEAP: usize = 64 << 20;

/// A turn's line to the host: which of [`TURNS`], and how long it took.
#[cfg_attr(
    feature = "host",
    allow(dead_code, reason = "used by the guest half of this dual-compiled test")
)]
pub fn turn_line(turn: usize, micros: u64) -> String {
    format!("turn {}={micros}", TURNS[turn])
}

/// Parses a `turn ...` line into which of [`TURNS`] it was, and its microseconds.
#[cfg_attr(
    feature = "guest",
    allow(dead_code, reason = "used by the host half of this dual-compiled test")
)]
pub fn turn_of(line: &str) -> Option<(usize, u64)> {
    let (name, micros) = line.strip_prefix("turn ")?.split_once('=')?;
    Some((TURNS.iter().position(|turn| *turn == name)?, micros.parse().ok()?))
}

#[guest]
pub use guest::Work;

#[guest]
mod guest {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::os::unix::fs::FileExt as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// The VM's own directory, on its fork.
    const DIR: &str = "/var/work";
    /// The heap's words a page, and how many of a page's hold what doesn't compress: a third, as
    /// zram finds of a program's memory, more or less.
    const WORDS: usize = 4096 / 8;
    const RANDOM_WORDS: usize = WORDS / 3;
    /// The `files` turn's files: as many as the VM keeps, each of a mebibyte.
    const FILES: u64 = 16;
    const FILE: usize = 1 << 20;
    /// One in this many pauses is a long sleep.
    const SLEEPS: u64 = 24;

    /// As many of its last commits as a `git` turn reads back.
    const COMMITS: usize = 20;
    /// As many of its last turns as the Python turn's database keeps, a slot each.
    const SLOTS: u64 = 4;

    /// Its arguments: the VM, the turn, its slot, and what the database holds, each slot's turn.
    const PYTHON: &str = r#"
import asyncio, decimal, email.message, http.client, json, sqlite3, ssl, sys, urllib.parse
vm, turn, slot = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
held = [tuple(map(int, row.split(":"))) for row in sys.argv[4:]]
def rows(turn, count):
    return [{"id": i, "name": f"row {i} of turn {turn} of {vm}", "tags": [i % 7, i % 11]} for i in range(count)]
made = rows(turn, 20000)
assert json.loads(json.dumps(made)) == made, "the rows, read back"
db = sqlite3.connect("turns.db")
db.execute("create table if not exists turns (slot integer primary key, turn integer, body text)")
found = db.execute("select slot, turn, body from turns order by slot").fetchall()
slots = [(at, of) for at, of, _ in found]
assert slots == held, f"the slots' turns are {slots}, not {held}"
for _, of, body in found:
    assert json.loads(body) == rows(of, 1000), f"turn {of}'s rows"
db.execute("insert or replace into turns values (?, ?, ?)", (slot, turn, json.dumps(made[:1000])))
db.commit()
"#;

    /// Numbers of no use to a compressor, from a seed (SplitMix64).
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn between(&mut self, least: u64, most: u64) -> u64 {
            least + self.next() % (most - least + 1)
        }
    }

    /// What page `at` of `vm`'s heap holds, written in turn `turn`.
    fn fill(page: &mut [u64], vm: u64, at: usize, turn: u64) {
        let mut random = Random(vm ^ ((at as u64) << 32 | turn));
        page[..RANDOM_WORDS].fill_with(|| random.next());
        page[RANDOM_WORDS..].fill(at as u64);
    }

    pub struct Work {
        /// Its VM's own number, which everything it writes names.
        vm: u64,
        random: Random,
        turns: u64,
        heap: Vec<u64>,
        /// The turns that last wrote the heap's first third, in use at every turn, and the rest.
        heap_written: [u64; 2],
        /// The turn whose rows each of the database's slots holds.
        slots: BTreeMap<u64, u64>,
        /// The turns of its last [`COMMITS`] commits, the newest first.
        commits: VecDeque<u64>,
        /// How many files it wrote.
        files: u64,
    }

    impl Work {
        /// Its files made, its heap filled, and each kind of turn taken once: the memory a VM of
        /// the host's holds, before the host counts it as ready.
        pub fn new() -> Self {
            let mut seed = [0; 8];
            let random = fs::File::open("/dev/urandom").expect("/dev/urandom");
            random.read_exact_at(&mut seed, 0).expect("reading /dev/urandom");
            for dir in ["repo", "files", "tmp"] {
                fs::create_dir_all(format!("{DIR}/{dir}")).expect("making the work's directories");
            }
            fs::write(format!("{DIR}/turn.py"), PYTHON).expect("writing turn.py");
            let vm = u64::from_ne_bytes(seed);
            let mut heap = vec![0; HEAP / 8];
            for (at, page) in heap.chunks_exact_mut(WORDS).enumerate() {
                fill(page, vm, at, 0);
            }
            let mut work = Self {
                vm,
                random: Random(vm),
                turns: 0,
                heap,
                heap_written: [0; 2],
                slots: BTreeMap::new(),
                commits: VecDeque::new(),
                files: 0,
            };
            work.run("repo", &["git", "init", "-q"]);
            for turn in 0..TURNS.len() {
                work.turn(turn);
            }
            work
        }

        /// How long the VM is idle now, and which of [`TURNS`] comes then.
        pub fn next(&mut self) -> (Duration, usize) {
            let wake = TURNS.len() - 1;
            match self.random.next() % SLEEPS {
                0 => (Duration::from_secs(self.random.between(300, LONGEST_SLEEP)), wake),
                _ => {
                    let turn = self.random.next() as usize % wake;
                    (Duration::from_secs(self.random.between(5, 60)), turn)
                }
            }
        }

        /// Takes a turn, the one of [`TURNS`] given, and says how long it took, in microseconds.
        pub fn turn(&mut self, turn: usize) -> u64 {
            let began = Instant::now();
            self.turns += 1;
            match TURNS[turn] {
                "compile" => self.compile(),
                "git" => self.commit(),
                "files" => self.files(),
                _ => self.python(),
            }
            self.use_heap(TURNS[turn] == WAKE);
            began.elapsed().as_micros() as u64
        }

        /// Runs `argv` in the work's `dir`, and gives what it wrote to its standard output.
        fn run(&self, dir: &str, argv: &[&str]) -> Vec<u8> {
            let output = Command::new(argv[0])
                .args(&argv[1..])
                .current_dir(format!("{DIR}/{dir}"))
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", DIR)
                .env("TMPDIR", format!("{DIR}/tmp"))
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "user.name")
                .env("GIT_CONFIG_VALUE_0", "cell")
                .env("GIT_CONFIG_KEY_1", "user.email")
                .env("GIT_CONFIG_VALUE_1", "cell@localhost")
                .stdin(Stdio::null())
                .output()
                .unwrap_or_else(|err| panic!("running {argv:?}: {err}"));
            assert!(
                output.status.success(),
                "turn {}: {argv:?}: {}: {}",
                self.turns,
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }

        fn python(&mut self) {
            let slot = self.turns % SLOTS;
            let mut args = vec![format!("{:x}", self.vm), self.turns.to_string(), slot.to_string()];
            args.extend(self.slots.iter().map(|(slot, turn)| format!("{slot}:{turn}")));
            let mut argv = vec!["python3", "turn.py"];
            argv.extend(args.iter().map(String::as_str));
            self.run(".", &argv);
            self.slots.insert(slot, self.turns);
        }

        fn compile(&self) {
            // Its answer is the turn's and the VM's own, so that a stale or torn binary, and another
            // VM's, fail it.
            let turn = self.turns;
            let says = format!("turn {turn} of {:x} adds up to", self.vm);
            let source = format!(
                "#include <stdio.h>\n\
                 int main(void) {{\n\
                 unsigned long sum = 0;\n\
                 for (unsigned long i = 0; i <= {turn}; i++) sum += i;\n\
                 return printf(\"{says} %lu\\n\", sum) < 0;\n}}\n"
            );
            fs::write(format!("{DIR}/tmp/turn.c"), source).expect("writing turn.c");
            self.run("tmp", &["gcc", "-O1", "-o", "turn", "turn.c"]);
            let said = self.run("tmp", &["./turn"]);
            let said = String::from_utf8_lossy(&said);
            let right = format!("{says} {}\n", turn * (turn + 1) / 2);
            assert!(said == right, "turn {turn}: its program says {said:?}, not {right:?}");
        }

        /// The file of notes that turn `turn` commits, and what it holds.
        fn notes(&self, turn: u64) -> (String, Vec<u8>) {
            let line = format!("turn {turn} of {:x}\n", self.vm);
            (format!("notes-{}", turn % 50), line.repeat(500).into_bytes())
        }

        fn commit(&mut self) {
            let turn = self.turns;
            let (name, notes) = self.notes(turn);
            fs::write(format!("{DIR}/repo/{name}"), notes).expect("writing notes");
            // Never what another file reads as by now, which would make it right.
            self.run("repo", &["git", "add", &name]);
            self.run("repo", &["git", "commit", "-q", "-m", &format!("Turn {turn}")]);
            self.commits.push_front(turn);
            self.commits.truncate(COMMITS);
            self.run("repo", &["git", "diff", "--quiet", "HEAD"]);
            // As many of the commits before as it takes, and no more as they add up: a turn's work
            // is the same hours later. Each is of its turn's file alone. A line of the notes starts
            // with its sign and a small letter, never as a subject or a file's name.
            let last = format!("-{COMMITS}");
            let log = self.run("repo", &["git", "log", "-p", "--format=%s", &last]);
            let log = String::from_utf8_lossy(&log);
            let named = |line: &&str| line.starts_with("Turn ") || line.starts_with("+++ ");
            let commits: Vec<_> = log.lines().filter(named).collect();
            let made: Vec<_> = (self.commits.iter())
                .flat_map(|turn| [format!("Turn {turn}"), format!("+++ b/{}", self.notes(*turn).0)])
                .collect();
            assert!(commits == made, "turn {turn}: the last commits are {commits:?}, not {made:?}");
            // This turn's notes and an earlier commit's, as git keeps them, and as the file of that
            // name holds them, a later commit's if one wrote it since.
            for back in [0, self.random.between(0, self.commits.len() as u64 - 1)] {
                let of = self.commits[back as usize];
                let (name, notes) = self.notes(of);
                let kept = self.run("repo", &["git", "show", &format!("HEAD~{back}:{name}")]);
                assert!(kept == notes, "turn {turn}: turn {of}'s commit holds other notes");
                let (_, notes) = (self.commits.iter().map(|turn| self.notes(*turn)))
                    .find(|(last, _)| *last == name)
                    .expect("that commit's own, or a later one's");
                let read = fs::read(format!("{DIR}/repo/{name}")).expect("reading notes");
                assert!(read == notes, "turn {turn}: {name} holds other notes than it was written");
            }
        }

        /// The path of the `nth` of the VM's files, and what it holds.
        fn file(&self, nth: u64) -> (String, Vec<u8>) {
            let line = format!("file {nth} of {:x}, a line like the others of it\n", self.vm);
            let mut text = line.repeat(FILE / line.len() + 1).into_bytes();
            text.truncate(FILE);
            (format!("{DIR}/files/{}", nth % FILES), text)
        }

        fn files(&mut self) {
            let nth = self.files;
            let (path, text) = self.file(nth);
            fs::write(&path, text).unwrap_or_else(|err| panic!("writing {path}: {err}"));
            fs::File::open(&path).and_then(|file| file.sync_all()).expect("fsyncing a file");
            self.files += 1;
            let before = self.random.between(nth.saturating_sub(FILES - 1), nth);
            let (path, text) = self.file(before);
            let read = fs::read(&path).unwrap_or_else(|err| panic!("reading {path}: {err}"));
            assert!(read == text, "{path}, written as file {before}, reads as something else");
        }

        /// Checks and writes anew the heap's first third, in use at every turn, or `all` of it.
        fn use_heap(&mut self, all: bool) {
            let hot = self.heap.len() / WORDS / 3;
            let mut expected = [0; WORDS];
            for (at, page) in self.heap.chunks_exact_mut(WORDS).enumerate() {
                let written = self.heap_written[usize::from(at >= hot)];
                if at >= hot && !all {
                    break;
                }
                fill(&mut expected, self.vm, at, written);
                assert!(
                    page == expected,
                    "page {at} of the heap isn't what turn {written} wrote to it"
                );
                fill(page, self.vm, at, self.turns);
            }
            self.heap_written[0] = self.turns;
            if all {
                self.heap_written[1] = self.turns;
            }
        }
    }
}
