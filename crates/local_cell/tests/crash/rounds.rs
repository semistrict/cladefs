// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The crash tests' rounds: a cell's random workloads, its disk failing at random operations, and what
//! it is once closed and opened again checked; each a function of its seed and of the directory it is
//! given, as long as the directory's file system fails at what the cell's calls decide alone. The
//! crash tests run them in a serial directory ([`MemDir::serial`]); the Shuttle tests with the
//! cell's threads, on schedules of Shuttle's seeded by the rounds (tests/shuttle/crash.rs).

use bucket_cell::layout::NewVersion;
use extent_device::{ExtentId, SealedExtent};
use local_cell::{
    Described, Description, Dir as _, EphemeralOpening, File as _, LocalCell, MemDir, Opening,
    Options,
};
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::collections::{BTreeMap, BTreeSet};

pub const BLOCK: usize = 4096;
pub const CELL: bucket_cell::layout::CellId = bucket_cell::layout::test_cell(3);
/// How many closing rounds the tests run.
pub const ROUNDS: u64 = 300;
const STEPS: usize = 200;
/// The operations of a workload that its round's file system may fail from.
pub const FAILING: u64 = 600;
/// How often a round's cell closes, and is opened again.
const LIVES: usize = 3;

/// Small segments, large extents and index files, so that workloads make many of each. cladefs:
/// and extents small enough that a segment fills between commits, holding a segment and an extent
/// at most, so that commits span segments, sealing extents in those filled (TASK-92.41): with
/// extents of 64 MiB, none ever filled, and no round made such a commit.
pub const OPTIONS: Options = Options {
    max_extent: 48 << 10,
    segment_size: 16 << 10,
    segment_age: std::time::Duration::from_secs(3600),
    large_extent: 24 << 10,
    open_files: 3,
};

/// cladefs: what a round's cell is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// A persistent cell, which the bucket holds nothing of.
    Persistent,
    /// An ephemeral cell.
    Ephemeral,
}

/// The rounds' cells.
pub const DESCRIPTION: Description =
    Description { block_size: BLOCK as u32, capacity: 4 << 20, cell: CELL };

impl Kept {
    /// A new cell in `dir`.
    fn made(self, dir: MemDir) -> LocalCell<MemDir> {
        LocalCell::make(&dir, DESCRIPTION).unwrap();
        self.opened(dir).unwrap()
    }

    /// The cell in `dir`, opened as it closed there.
    fn opened(self, dir: MemDir) -> anyhow::Result<LocalCell<MemDir>> {
        let ephemeral = self == Self::Ephemeral;
        let closed = LocalCell::recover(dir, Described { ephemeral, ..DESCRIPTION.into() })?;
        if !ephemeral {
            return closed.open(OPTIONS, Opening::new(CELL));
        }
        let keys = bucket_cell::testing::ring([CELL]);
        closed.open_ephemeral(
            OPTIONS,
            EphemeralOpening { parent: None, keys, cache: None, held: None },
        )
    }
}

/// What a cell holds: its extents' contents, and its root.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Model {
    pub extents: BTreeMap<ExtentId, Vec<u8>>,
    pub root: Vec<u8>,
}

impl std::fmt::Debug for Model {
    /// Each extent's sequence number, length and hash, and the root.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let extents: Vec<_> = self
            .extents
            .iter()
            .map(|(extent, data)| {
                (
                    extent.sequence,
                    data.len() / BLOCK,
                    rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
                        data,
                        &rapidhash::v1::DEFAULT_RAPID_SECRETS,
                    ) as u16,
                )
            })
            .collect();
        write!(f, "{extents:?} root {:?}", String::from_utf8_lossy(&self.root))
    }
}

/// One to `most` blocks of data, which compress, or, half the time, don't: cladefs: segments of
/// parts stored compressed and of parts stored raw, which the kept rounds' passes compact alike.
fn random_data(rng: &mut StdRng, most: usize) -> Vec<u8> {
    let blocks = rng.random_range(1..=most);
    random_blocks(rng, blocks)
}

/// `blocks` blocks of data, which compress, or, half the time, don't.
fn random_blocks(rng: &mut StdRng, blocks: usize) -> Vec<u8> {
    if rng.random_bool(0.5) {
        return (0..blocks * BLOCK).map(|_| rng.random()).collect();
    }
    let byte: u8 = rng.random();
    (0..blocks * BLOCK).map(|i| byte ^ (i / BLOCK) as u8).collect()
}

/// cladefs: the blocks of each of a burst's extents: under `large_extent`, so that the open segment
/// holds it.
const BURST_BLOCKS: usize = OPTIONS.large_extent as usize / BLOCK - 1;

/// cladefs: how many extents a burst writes between two commits: more than two segments hold at
/// most (`Options::segment_limit`), so that one fills, and the commit after spans segments
/// (TASK-92.41), however full the open segment was, and though an uploader closes it once among
/// them, as it may between two commits. Without bursts, a commit spanned segments only after a
/// long run of writes, which an uploader's closing, when it came, cut short: the kept rounds made
/// 26 to 33 such commits in 100 on the Mac, and 20 once in CI, at their bound (TASK-431).
const BURST: usize =
    2 * (OPTIONS.segment_size + OPTIONS.max_extent) as usize / (BURST_BLOCKS * BLOCK) + 1;

/// A workload under way: the cell, what it holds, and what its commits began with.
struct Run<'a> {
    cell: &'a LocalCell<MemDir>,
    epochs: &'a mut Vec<Model>,
    model: Model,
    /// The extents written since the last commit.
    open: Vec<ExtentId>,
    next_sequence: u64,
    /// cladefs: the versions made, if the workload makes them ([`workload_versioning`]).
    versions: Option<Vec<Made>>,
}

/// cladefs: a version a workload made: its commit's index in its epochs, the version, and the
/// commit `commit_version` returned, if it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made {
    pub epoch: usize,
    pub cut: NewVersion,
    pub commit: Option<u64>,
}

impl Run<'_> {
    /// A new extent of `data`.
    async fn write_new(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        let extent = ExtentId::new(self.cell.description().cell.id, self.next_sequence);
        self.next_sequence += 1;
        let result = self.cell.write(extent, 0, &data).await;
        if result.is_ok() {
            self.model.extents.insert(extent, data);
            self.open.push(extent);
        }
        result
    }

    /// More of an open extent, over what it holds or past it.
    async fn write_more(&mut self, rng: &mut StdRng) -> anyhow::Result<()> {
        let extent = self.open[rng.random_range(0..self.open.len())];
        let held = self.model.extents[&extent].len() / BLOCK;
        let offset = rng.random_range(0..=held);
        let data = random_data(rng, 2);
        let result = self.cell.write(extent, (offset * BLOCK) as u64, &data).await;
        if result.is_ok() {
            let contents = self.model.extents.get_mut(&extent).unwrap();
            if contents.len() < offset * BLOCK + data.len() {
                contents.resize(offset * BLOCK + data.len(), 0);
            }
            contents[offset * BLOCK..offset * BLOCK + data.len()].copy_from_slice(&data);
        }
        result
    }

    /// Frees an extent the cell holds.
    fn free(&mut self, rng: &mut StdRng) -> anyhow::Result<()> {
        let extents: Vec<_> = self.model.extents.keys().copied().collect();
        let extent = extents[rng.random_range(0..extents.len())];
        let result = self.cell.free(extent);
        if result.is_ok() {
            self.model.extents.remove(&extent);
            self.open.retain(|open| *open != extent);
        }
        result
    }

    /// A commit, setting the root or not.
    async fn commit(&mut self, rng: &mut StdRng) -> anyhow::Result<()> {
        let root = rng.random_bool(0.5).then(|| format!("root {}", self.epochs.len()));
        if let Some(root) = &root {
            self.model.root = root.clone().into_bytes();
        }
        self.epochs.push(self.model.clone());
        self.open.clear();
        self.cell.commit(root.as_deref().map(str::as_bytes)).await
    }

    /// cladefs: a version of what it committed, its commit closing the open segment. A version's
    /// commit commits nothing of the guest's (boards 14745, 14746), so its epoch holds what the
    /// last commit held, open extents remain open, and `NotQuiescent` (a full segment since the
    /// last commit) makes no commit.
    async fn version(&mut self) -> anyhow::Result<()> {
        // Named by the commit it is to be, one of its own across the workloads.
        let id = self.cell.last_commit()? + 1;
        let cut = NewVersion { id, keep_last: None };
        let result = self.cell.commit_version(cut, false).await;
        if result.as_ref().is_err_and(|err| err.is::<local_cell::NotQuiescent>()) {
            return Ok(());
        }
        let versions = self.versions.as_mut().expect("a versioning workload");
        self.epochs.push(self.epochs.last().expect("initial epoch").clone());
        let epoch = self.epochs.len() - 1;
        let commit = result.as_ref().ok().copied();
        versions.push(Made { epoch, cut, commit });
        result.map(drop)
    }

    /// Write a burst, leaving its extents open until the next commit.
    async fn write_burst(&mut self, rng: &mut StdRng) -> anyhow::Result<()> {
        for _ in 0..BURST {
            self.write_new(random_blocks(rng, BURST_BLOCKS)).await?;
        }
        Ok(())
    }

    async fn burst(&mut self, rng: &mut StdRng) -> anyhow::Result<()> {
        self.write_burst(rng).await?;
        self.commit(rng).await
    }

    async fn scheduled_burst(&mut self, rng: &mut StdRng) -> anyhow::Result<(u64, BTreeSet<u64>)> {
        let first = self.open.len();
        self.write_burst(rng).await?;
        // Checkpoint cadence counts local WAL segments. Once we commit, the uploader can
        // replace several of these runs with locations in a single bucket object before
        // we even return from commit (board 17474). Each fresh extent is one small write.
        let mut segments = BTreeSet::new();
        for &extent in &self.open[first..] {
            let place = self.cell.place(extent)?;
            let Some(local_cell::Place::Run { number, .. }) = place else {
                panic!("expected a local run for burst extent {extent:?}, got {place:?}");
            };
            segments.insert(number);
        }
        self.commit(rng).await?;
        Ok((self.cell.last_commit()?, segments))
    }
}

/// Runs a random workload on `cell`, which holds `model`, as its last commit has it, until it ends or
/// the cell fails, recording in `epochs` what each commit began with. What it wrote since its last
/// commit is the cell's still.
pub async fn workload(
    rng: &mut StdRng,
    cell: &LocalCell<MemDir>,
    epochs: &mut Vec<Model>,
    model: Model,
) {
    workload_uploading(rng, cell, epochs, model, None).await
}

/// cladefs: what a workload waits for at chosen steps: at each step in `.0`, a burst whose commit
/// spans segments, then `.1` of that commit's epoch and the distinct local segments the
/// burst's extents landed in, which waits for it uploaded and acknowledged.
pub type Uploading<'a> = (
    &'a [usize],
    &'a dyn Fn(u64, BTreeSet<u64>) -> futures::future::BoxFuture<'static, anyhow::Result<()>>,
);

/// cladefs: runs a random workload as [`workload`] does, but at the step `uploading` names, if the
/// cell has not failed by then, a burst, then waiting as it says: so that the kept rounds' commits
/// span segments and are acknowledged by the uploader in most rounds by what the round does, not
/// by how fast a workload ran against the uploader's interval of real time (board 1738, board
/// 1852): an optimized build's workloads ended before the uploader's first tick.
pub async fn workload_uploading(
    rng: &mut StdRng,
    cell: &LocalCell<MemDir>,
    epochs: &mut Vec<Model>,
    model: Model,
    uploading: Option<Uploading<'_>>,
) {
    run(rng, cell, epochs, model, uploading, false).await;
}

/// cladefs: runs a random workload as [`workload`] does, which also makes versions now and then:
/// returns those it made.
#[allow(
    dead_code,
    reason = "the crash test's rounds make versions; Shuttle's, sharing these, don't"
)]
pub async fn workload_versioning(
    rng: &mut StdRng,
    cell: &LocalCell<MemDir>,
    epochs: &mut Vec<Model>,
    model: Model,
) -> Vec<Made> {
    run(rng, cell, epochs, model, None, true).await
}

/// The workloads' steps: as [`workload_uploading`] says, making versions if `versioning`, drawing
/// nothing more of `rng` if not.
async fn run(
    rng: &mut StdRng,
    cell: &LocalCell<MemDir>,
    epochs: &mut Vec<Model>,
    model: Model,
    uploading: Option<Uploading<'_>>,
    versioning: bool,
) -> Vec<Made> {
    let next_sequence = cell.info().unwrap().next_sequence;
    let versions = versioning.then(Vec::new);
    let mut run = Run { cell, epochs, model, open: Vec::new(), next_sequence, versions };
    for step in 0..STEPS {
        if versioning && rng.random_ratio(1, 12) {
            if run.version().await.is_err() {
                break;
            }
            continue;
        }
        if let Some((_, wait)) = uploading.filter(|(steps, _)| steps.contains(&step)) {
            let waited = match run.scheduled_burst(rng).await {
                Ok((epoch, segments)) => wait(epoch, segments).await,
                Err(err) => Err(err),
            };
            if waited.is_err() {
                break;
            }
        }
        let result = match rng.random_range(0..15) {
            // A new extent, small or large.
            0..=3 => run.write_new(random_data(rng, 8)).await,
            4..=5 if !run.open.is_empty() => run.write_more(rng).await,
            6..=7 if !run.model.extents.is_empty() => run.free(rng),
            8..=12 => run.commit(rng).await,
            // cladefs: the open segment closed between commits, as an uploader has it closed
            // (TASK-92.16).
            13 => cell.close_now().await.map(drop),
            // cladefs: a burst, a quarter of the time: each writes more than two segments.
            14 if rng.random_ratio(1, 4) => run.burst(rng).await,
            _ => Ok(()),
        };
        if result.is_err() {
            break;
        }
    }
    run.versions.unwrap_or_default()
}

/// What `cell` holds.
fn contents(cell: &LocalCell<MemDir>) -> Model {
    let mut extents = BTreeMap::new();
    for (extent, len) in cell.extents().unwrap() {
        let mut data = vec![0; len as usize];
        cell.read(extent, 0, &mut data).unwrap();
        extents.insert(extent, data);
    }
    Model { extents, root: cell.root().unwrap() }
}

/// What a directory holds: each file's path, with its length and a hash of its contents; and each
/// directory's, with neither. cladefs: of a framed file's data, opened under the cell's keys
/// (`UNKEPT_DEK`'s); of no other file's, its length alone: every raw file and framed object is
/// encrypted under salts drawn at random (TASK-411.28), so their bytes differ from run to run, but
/// not their lengths, nor what they hold.
type Digest = BTreeMap<String, Option<(u64, u64)>>;

/// What `dir` holds.
fn digest(dir: &MemDir) -> Digest {
    let mut digest = BTreeMap::new();
    let mut paths = vec![String::new()];
    while let Some(path) = paths.pop() {
        // A directory lists, a file opens.
        let held = match dir.list(&path) {
            Ok(names) => {
                let child = |name| if path.is_empty() { name } else { format!("{path}/{name}") };
                paths.extend(names.into_iter().map(child));
                None
            }
            Err(_) => {
                let file = dir.open(&path, false).unwrap();
                let mut data = vec![0; file.size().unwrap() as usize];
                file.read_at(&mut data, 0).unwrap();
                let keys = bucket_cell::testing::ring([CELL]);
                let opened = match path.starts_with("segments/") || path.starts_with("extents/") {
                    true => extent_frame::data(&data, &keys.of(CELL.id)).ok(),
                    false => None,
                };
                Some((
                    data.len() as u64,
                    opened.map_or(0, |data| {
                        rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
                            &data,
                            &rapidhash::v1::DEFAULT_RAPID_SECRETS,
                        )
                    }),
                ))
            }
        };
        digest.insert(path, held);
    }
    digest
}

/// The directories a round left, each named, in order: as each of its closings left it.
pub type Left = Vec<(&'static str, Digest)>;

/// What `run` returned, run twice at once, two futures of the test's task: a round's two runs, in
/// the time of one, whose directories [`same`] compares.
pub async fn twice<T>(run: impl AsyncFn() -> T) -> (T, T) {
    futures::join!(run(), run())
}

/// Checks that round `round`, run twice, left the same directories, `first` and `second`, of which
/// each run leaves as many: a round that stops early panics rather than return.
pub fn same(round: u64, first: &Left, second: &Left) {
    for ((name, first), (_, second)) in first.iter().zip(second) {
        let paths: BTreeSet<_> = first.keys().chain(second.keys()).collect();
        let differing: Vec<_> =
            paths.into_iter().filter(|path| first.get(*path) != second.get(*path)).collect();
        assert_eq!(differing, Vec::<&String>::new(), "round {round}: {name} differs");
    }
}

/// Files of a cell's that it did not close with, `has` being those it did, as an opening or a process
/// before may have left: whatever they are called, they are nothing of the cell's, and go as it opens.
fn leave_strays(dir: &MemDir, has: &BTreeSet<String>) {
    let cell = base32_id::Padded(CELL.id);
    for kind in ["segments", "extents", "open-segments", "open-extents"] {
        for number in [0, 1, 2, 1000].map(base32_id::Padded) {
            let path = format!("{kind}/{cell}/{number}");
            if !has.contains(&path) && dir.open(&path, false).is_err() {
                let stray = dir.create(&path, true).unwrap();
                stray.write_at(&[0xa5; BLOCK], 0).unwrap();
            }
        }
    }
}

/// `cell`, in `dir`, closed and opened again, as `kept` says, files left beside those it closed with:
/// none if it can't be closed whole.
async fn reopened(kept: Kept, cell: LocalCell<MemDir>, dir: &MemDir) -> Option<LocalCell<MemDir>> {
    cell.close().await.ok()?;
    drop(cell);
    let files = dir.index().map(|index| index.files(CELL.id)).unwrap_or_default();
    leave_strays(dir, &files);
    let cell = kept.opened(dir.clone()).expect("a cell closed whole opens");
    let data = |path: &String| path.starts_with("segments/") || path.starts_with("extents/");
    let left = dir.files().into_iter().map(|(path, _)| path);
    assert!(left.filter(data).all(|path| files.contains(&path)), "a file it closed without stays");
    Some(cell)
}

/// What a closing round saw.
pub struct Closed {
    /// The directories it left.
    pub left: Left,
    /// Whether its cell closed whole each time.
    pub whole: bool,
    /// Whether its disk failed a thread of the cell's own first, framing ([`MemDir::failed_elsewhere`]).
    #[allow(
        dead_code,
        reason = "Shuttle's rounds count them; the crash test's, sharing these, don't"
    )]
    pub elsewhere: bool,
}

/// Round `round` of the closing rounds, its cell, kept as `kept` says, in `dir`: after each of its
/// random workloads it closes, and opens again as of its last commit, nothing else that its directory
/// has of it. Half the rounds' disks fail from a random operation of the first workload on: then it
/// closes whole, or says that it can't.
pub async fn closing(round: u64, dir: MemDir, kept: Kept) -> Closed {
    let mut rng = StdRng::seed_from_u64(round);
    let mut left = Vec::new();
    let mut cell = kept.made(dir.clone());
    let mut model = Model::default();
    let failing = rng.random_range(0..FAILING);
    dir.fail_after(rng.random_bool(0.5).then_some(failing));
    let mut elsewhere = false;
    for life in ["its first closing", "its second", "its third"] {
        let before = cell.last_commit().unwrap();
        let mut epochs = vec![model];
        workload(&mut rng, &cell, &mut epochs, epochs[0].clone()).await;
        let failed = dir.has_failed();
        elsewhere |= dir.failed_elsewhere();
        dir.fail_after(None);
        // One that failed closes whole only if it had committed nothing.
        let last = cell.last_commit().unwrap_or(before);
        let Some(opened) = reopened(kept, cell, &dir).await else {
            assert!(failed, "round {round}: a cell whose disk failed it nothing didn't close");
            return Closed { left, whole: false, elsewhere };
        };
        cell = opened;
        let epoch = (last - before) as usize;
        model = epochs.swap_remove(epoch);
        assert_eq!(contents(&cell), model, "round {round}, {life}: epoch {epoch} differs");
        left.push((life, digest(&dir)));
        // What it holds is sealed, and minting resumes past it.
        let info = cell.info().unwrap();
        for (extent, _) in cell.extents().unwrap() {
            assert!(extent.sequence < info.next_sequence, "round {round}, {life}");
            let error = cell.write(extent, 0, &[0; BLOCK]).await.expect_err("rewrote an extent");
            assert_eq!(error.downcast_ref::<SealedExtent>(), Some(&SealedExtent(extent)));
        }
    }
    assert_eq!(left.len(), LIVES);
    // Its open segment closed by a commit, its footers say what it holds as of that commit, which its
    // audit asserts as it closes it (TASK-165.9's AC #5).
    cell.close_segment().unwrap();
    cell.commit(None).await.unwrap_or_else(|e| panic!("round {round}: a commit failed: {e:?}"));
    Closed { left, whole: true, elsewhere }
}

/// cladefs: round `round` of the versioning rounds: a cell that makes versions in its random workloads
/// has them, each at its commit, once closed and opened again, as long as its bucket lacks them
/// (TASK-476).
#[allow(
    dead_code,
    reason = "the crash test's rounds make versions; Shuttle's, sharing these, don't"
)]
pub async fn versioning(round: u64) {
    let mut rng = StdRng::seed_from_u64(round);
    let dir = MemDir::serial();
    let kept = Kept::Persistent;
    let mut cell = kept.made(dir.clone());
    let mut model = Model::default();
    let mut expected: Vec<(u64, NewVersion)> = Vec::new();
    for life in 0..LIVES {
        let before = cell.last_commit().unwrap();
        let mut epochs = vec![model];
        let made = workload_versioning(&mut rng, &cell, &mut epochs, epochs[0].clone()).await;
        for made in &made {
            let commit = before + made.epoch as u64;
            assert_eq!(made.commit, Some(commit), "round {round}, life {life}: {made:?}'s commit");
            expected.push((commit, made.cut));
        }
        let last = cell.last_commit().unwrap();
        cell = reopened(kept, cell, &dir).await.expect("a disk that failed nothing");
        model = epochs.swap_remove((last - before) as usize);
        assert_eq!(cell.last_commit().unwrap(), last, "round {round}, life {life}");
        assert_eq!(contents(&cell), model, "round {round}, life {life}");
        assert_eq!(cell.local_versions(0), expected, "round {round}, life {life}");
    }
}
