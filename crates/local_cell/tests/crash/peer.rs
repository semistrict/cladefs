// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Crashes of a cell whose commits a backup peer answers for (`docs/design/peer-wal.md`), behind on
//! framing several segments, which its flushes synced nothing of, then of an opening after one,
//! every write of it the last in turn; and of a commit made again after one a full disk refused.
//! The rounds (`rounds`) come on few such states, each at random. A cell whose own disk answers for
//! its commits goes through the same.

use super::rounds::{BLOCK, CELL, Kept, Model, OPTIONS, contents, random_blocks};
use extent_device::ExtentId;
use local_cell::{Dir as _, File as _, LocalCell, MemDir};
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};

/// The bytes of an extent stored on its own, and of the most one stored in a segment takes.
const OWN: usize = OPTIONS.large_extent as usize;
const MOST: usize = OWN - BLOCK;

/// How many commits the cell closes a segment after, before one that spans two: with one framed
/// (`Refused::Raw`), two more, of which a power loss may keep the later's alone.
const CLOSED: usize = 3;

/// The numbers of the next extents `cell` takes, in order.
fn next_extents(cell: &LocalCell<MemDir>) -> impl Iterator<Item = ExtentId> + use<> {
    (cell.info().unwrap().next_sequence..).map(|sequence| ExtentId::new(CELL.id, sequence))
}

/// Commits extents of `lens` bytes, which `seed` draws, and adds what `cell` holds then to `held`,
/// what it held at each commit. Some don't compress: a segment of those alone that do is framed in
/// a sector with its footer, which a power loss keeps whole or not at all, and never torn.
async fn commit(cell: &LocalCell<MemDir>, held: &mut Vec<Model>, seed: u64, lens: &[usize]) {
    let mut rng = StdRng::seed_from_u64(seed);
    for (extent, &len) in next_extents(cell).zip(lens) {
        let data = random_blocks(&mut rng, len / BLOCK);
        cell.write(extent, 0, &data).await.unwrap();
    }
    cell.commit(None).await.unwrap();
    held.push(contents(cell));
}

/// What the cell's disk refuses to sync, as it frames its segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Nothing: each segment closed is framed, durably.
    Nothing,
    /// The directory of framed files: the first segment is framed, its name not durable, and those
    /// after it wait for it.
    Framed,
    /// That of raw files, which goes first: none is framed but the first, whose entry its opening
    /// synced, and nothing says durably that there are others, if no flush synced theirs.
    Raw,
}

/// A cell stopped behind on framing its segments.
struct Behind {
    dir: MemDir,
    /// What it held at each commit.
    held: Vec<Model>,
    /// The last of them that its own disk keeps through a power loss.
    durable: usize,
}

/// A cell that closed a segment after each of some commits, its disk refusing the syncs of
/// `refused`, and then made one that spans two, the second open still: nothing after it says where
/// its commits end.
async fn behind(kept: Kept, refused: Refused) -> Behind {
    let dir = MemDir::serial();
    let cell = kept.made(dir.clone());
    let failing = match refused {
        Refused::Nothing => None,
        Refused::Framed => Some("segments"),
        Refused::Raw => Some("open-segments"),
    };
    dir.fail_syncs_of(
        failing.map(|kind| format!("{kind}/{}", dir.list(kind).unwrap()[0])).as_deref(),
    );
    let (mut held, mut framed) = (vec![contents(&cell)], 0);
    for closing in 1..=CLOSED {
        // The one on its own first: its number is the next one's if its commit is lost.
        commit(&cell, &mut held, closing as u64, &[OWN, BLOCK]).await;
        framed += usize::from(cell.close_now().await.is_ok());
    }
    let expected = match refused {
        Refused::Nothing => CLOSED,
        Refused::Framed => 0,
        Refused::Raw => 1,
    };
    assert_eq!(framed, expected, "segments framed, {refused:?} refused");
    // As many as a segment takes, then little enough in the next that the commit leaves it open.
    let mut spanning = vec![MOST; OPTIONS.segment_limit() as usize / MOST];
    spanning.extend([2 * BLOCK, OWN]);
    let before = local_cell::commits_spanning_segments();
    commit(&cell, &mut held, 0, &spanning).await;
    assert!(local_cell::commits_spanning_segments() > before, "the last commit spans no segments");
    let durable = if kept == Kept::PeerWal { framed } else { held.len() - 1 };
    // As it is now: dropped, the cell tries once more.
    Behind { dir: dir.killed(), held, durable }
}

/// The cell in `dir`, opened, which holds what it held at one of the commits of `held`, at `least`
/// or later; and which one.
fn reopened(
    kept: Kept,
    dir: MemDir,
    held: &[Model],
    least: usize,
    at: &str,
) -> (LocalCell<MemDir>, usize) {
    let cell = kept.opened(dir).unwrap_or_else(|e| panic!("{at}: the cell doesn't open: {e:?}"));
    let last = cell.last_commit().unwrap() as usize;
    assert!((least..held.len()).contains(&last), "{at}: commit {last}, not {least} or later");
    assert_eq!(contents(&cell), held[last], "{at}: what it holds at commit {last}");
    (cell, last)
}

/// Opens the cell in `dir` as [`reopened`] does, commits an extent stored on its own, under the
/// number of one of a commit lost, if any was, and loses power, in each of `losses` ways. What the
/// opening found is durable by then.
async fn goes_on(kept: Kept, dir: MemDir, held: &[Model], least: usize, (at, losses): (&str, u64)) {
    let (cell, last) = reopened(kept, dir.clone(), held, least, at);
    let mut held = held[..=last].to_vec();
    commit(&cell, &mut held, u64::MAX, &[OWN]).await;
    let least = if kept == Kept::PeerWal { last } else { last + 1 };
    for loss in 0..losses {
        let at = format!("{at}, going on, loss {loss}");
        drop(reopened(kept, dir.crash(loss), &held, least, &at));
    }
}

/// A power loss keeps any of what the cell wrote since its last syncs, torn or not.
pub async fn a_power_loss_leaves_a_prefix(kept: Kept, refused: Refused) {
    let Behind { dir, held, durable } = behind(kept, refused).await;
    for loss in 0..64 {
        for (crashed, how) in [(dir.crash(loss), "lost"), (dir.crash_corrupting(loss), "torn")] {
            let at = format!("{kept:?}, {refused:?}, {how} {loss}");
            goes_on(kept, crashed, &held, durable, (&at, 8)).await;
        }
    }
}

/// An opening after the cell's process was killed, all it wrote there, little of it durable, is cut
/// short at each of its writes, killed there, or its host losing power. Once one is done, what it
/// found is durable: a peer may let go of what it has.
pub async fn an_opening_cut_short_leaves_a_prefix(kept: Kept, refused: Refused) {
    let Behind { dir, held, durable } = behind(kept, refused).await;
    let all = held.len() - 1;
    for writes in 0.. {
        let cut = dir.killed();
        cut.fail_after(Some(writes));
        drop(kept.opened(cut.clone()));
        let whole = !cut.has_failed();
        let at = format!("{kept:?}, {refused:?}, cut at {writes}");
        let least = if whole { all } else { durable };
        for loss in 0..32 {
            drop(reopened(kept, cut.crash(loss), &held, least, &format!("{at}, loss {loss}")));
        }
        goes_on(kept, cut.killed(), &held, all, (&format!("{at}, killed"), 8)).await;
        if whole {
            assert!(writes > 0, "{at}: the opening wrote nothing");
            break;
        }
    }
}

/// `cell` in `dir`, with two extents it writes, each stored on its own, `data` what they hold, whose
/// commit a disk full of the first's file refuses; and the first, the second freed.
async fn refused(cell: &LocalCell<MemDir>, dir: &MemDir, data: [&[u8]; 2]) -> ExtentId {
    let extents: Vec<_> = next_extents(cell).take(2).collect();
    for (&extent, data) in extents.iter().zip(data) {
        cell.write(extent, 0, data).await.unwrap();
    }
    dir.disk().take_at_most(Some(BLOCK as u64));
    cell.commit(None).await.unwrap_err();
    dir.disk().take_at_most(None);
    cell.free(extents[1]).unwrap();
    extents[0]
}

/// What the extents of a commit refused hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holding {
    /// Data that compresses, framed in files of a sector or two, each made before the next extent
    /// is sealed.
    Compresses,
    /// Data that doesn't, framed in place, in the raw files, once every extent is sealed.
    Random,
}

/// A full disk refuses a commit the file of the second of two extents stored on their own, the
/// first's made; then, the second freed and a block of the first written, `at` bytes into it, the
/// commit is made again, the file's name the same, and the host loses power. A power loss keeps both
/// the old file and the new commit's record often enough only as few sectors of them are left to
/// it: the raw files of extents that don't compress are written back first, and not their names; and
/// a block alone, which the open segment holds too, is written again.
pub async fn a_commit_made_again_leaves_a_prefix(kept: Kept, holding: Holding, at: usize) {
    let dir = MemDir::serial();
    let cell = kept.made(dir.clone());
    let mut held = vec![contents(&cell)];
    let data = match holding {
        Holding::Compresses => vec![0x51; OWN],
        Holding::Random => random(1, OWN),
    };
    let extent = refused(&cell, &dir, [&data, &data]).await;
    written_back(&dir, |path| path.starts_with("open-extents/"));
    cell.write(extent, at as u64, &[0x52; BLOCK]).await.unwrap();
    cell.commit(None).await.unwrap();
    held.push(contents(&cell));
    let least = if kept == Kept::PeerWal { 0 } else { 1 };
    for loss in 0..1024 {
        let at = format!("{kept:?}, {holding:?}, written at {at}, loss {loss}");
        drop(reopened(kept, dir.crash(loss), &held, least, &at));
    }
}

/// As [`a_commit_made_again_leaves_a_prefix`] says, of extents that don't compress, the first
/// written to past its end, where its first framing is. The disk has written back all but that by
/// the time the host loses power: the raw file as the first commit framed it, the second's record,
/// and every name.
pub async fn a_longer_commit_made_again_leaves_a_prefix(kept: Kept) {
    let dir = MemDir::serial();
    let cell = kept.made(dir.clone());
    let mut held = vec![contents(&cell)];
    let extent = refused(&cell, &dir, [&random(1, OWN), &random(2, OWN)]).await;
    written_back(&dir, |path| path.starts_with("open-extents/"));
    cell.write(extent, OWN as u64, &random(3, BLOCK)).await.unwrap();
    cell.commit(None).await.unwrap();
    held.push(contents(&cell));
    written_back(&dir, |path| !path.contains("extents/"));
    for (path, _) in dir.files() {
        dir.sync_dir(path.rsplit_once('/').map_or("", |(parent, _)| parent)).unwrap();
    }
    let least = if kept == Kept::PeerWal { 0 } else { 1 };
    drop(reopened(kept, dir.synced(), &held, least, &format!("{kept:?}, longer")));
}

/// `len` bytes that don't compress, as `seed` draws them.
fn random(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..len).map(|_| rng.random()).collect()
}

/// The disk `dir` is on writes back its files at the paths `which` says, and not their names.
fn written_back(dir: &MemDir, which: impl Fn(&str) -> bool) {
    for (path, _) in dir.files().iter().filter(|(path, _)| which(path)) {
        dir.open(path, false).unwrap().sync().unwrap();
    }
}
