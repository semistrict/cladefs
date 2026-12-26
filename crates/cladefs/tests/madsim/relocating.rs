// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compaction (board 20034): a disk image whose writes leave its cell's segments mostly dead, which
//! the cell has the image's block device relocate the live blocks out of. A guest writes the image
//! through its daemon (`BLOCK_ATTACH`), each commit a few pages written over and over and a few
//! hardly ever, so that every segment keeps some of the latter for long.
//!
//! What must hold, the bucket's calls failing and the collector passing meanwhile, and the image's
//! host killed at any moment and the cell opened again there, or taken by another host:
//!
//! - **The image is one its guest committed**, whole, and no older than the last it was told is
//!   uploaded: relocating writes blocks again and frees where they were, which neither a crash
//!   between the two nor a reader may see.
//! - **A version reads as it was made**, whatever was relocated since from the extents it names.
//! - **The bucket holds about what is live**, not every segment some live page is left in: which
//!   nothing but relocation sees to, as no commit frees such a segment's extent.

use super::{
    collect_pass, collector, connect, guest, hosts, kill_down, manager, restart_host, try_take,
    world,
};
use bucket_cell::faults::Odds;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::control::proto::{CellKind, CreateCellRequest, DropVersionsRequest};
use cladefs::cladefsd::guest::Guest;
use cladefs::{CellId, Errno};
use madsim::rand::{Rng as _, thread_rng};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PAGE: u64 = 4096;

/// The image's pages, every [`HOT_EVERY`]th of them one written over and over.
const PAGES: u64 = 1024;
const HOT_EVERY: u64 = 16;

/// The pages a commit writes: these many of the others, in turn, among the hot ones. More than an
/// eighth of the commit's, under which the block device would find the extent sparse itself.
const COLD_WRITTEN: u64 = 3;
const HOT_WRITTEN: u64 = 13;

/// The most the bucket holds of the cell, once written over for long: its segments half live at
/// least, but those written since the last round, 64 of 64 KiB, and room for its checkpoints. With
/// nothing relocated it holds over 20 MiB, each of the last 300 commits' segments with a few live
/// pages.
const MOST_HELD: u64 = 14 << 20;

/// How long an attempt at what faults may fail is made for.
const TRIED_FOR: Duration = Duration::from_secs(120);

/// An image: what each of its pages holds, as [`page_of`] makes it, or nothing.
type Image = Vec<u64>;

/// The page of `tag`, which its first word says, the others noise, so that none compresses.
fn page_of(tag: u64) -> Vec<u8> {
    if tag == 0 {
        return vec![0; PAGE as usize];
    }
    // splitmix64.
    let noise = |word: u64| {
        let mut z = (tag << 16 | word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let words = (0..PAGE / 8).map(|word| if word == 0 { tag } else { noise(word) });
    words.flat_map(u64::to_le_bytes).collect()
}

/// What the guest asked for, and what it was told.
struct Asked {
    /// The image as of each commit, oldest first, from the newest known to have been recovered.
    commits: Vec<Arc<Image>>,
    /// The newest of them it was told is uploaded.
    uploaded: usize,
    /// The versions it was told are made, those before the newest commit uploaded.
    versions: Vec<(u64, Arc<Image>)>,
    /// The commits it was told are done.
    done: u64,
    next_tag: u64,
    next_cold: u64,
}

impl Asked {
    fn now(&self) -> Arc<Image> {
        self.commits.last().unwrap().clone()
    }

    /// The image written as `pages` say, a commit from here on, whatever it is told of it.
    fn commit(&mut self, pages: &BTreeMap<u64, u64>) {
        let mut image = Image::clone(&self.now());
        for (page, tag) in pages {
            image[*page as usize] = *tag;
        }
        self.commits.push(Arc::new(image));
    }

    /// `image` was read after its guest, or its host, went: one of the commits, which the next ones
    /// follow.
    fn recovered(&mut self, image: &Image) {
        let found = self.commits.iter().rposition(|commit| **commit == *image);
        let Some(found) = found else {
            let last = self.now();
            let differs = |page: &usize| image[*page] != last[*page];
            let other: Vec<_> = (0..PAGES as usize).filter(differs).collect();
            panic!("the image is none its guest committed: not the last at pages {other:?}");
        };
        assert!(
            found >= self.uploaded,
            "the image is as of commit {found}, {} told uploaded",
            self.uploaded
        );
        self.commits.truncate(found + 1);
    }

    /// The pages of the next commit, with what it writes to each.
    fn next(&mut self) -> BTreeMap<u64, u64> {
        let mut pages = BTreeMap::new();
        for _ in 0..COLD_WRITTEN {
            self.next_cold = (self.next_cold + 1) % PAGES;
            if self.next_cold.is_multiple_of(HOT_EVERY) {
                self.next_cold += 1;
            }
            pages.insert(self.next_cold, 0);
        }
        while pages.len() < (COLD_WRITTEN + HOT_WRITTEN) as usize {
            pages.insert(thread_rng().gen_range(0..PAGES / HOT_EVERY) * HOT_EVERY, 0);
        }
        for tag in pages.values_mut() {
            self.next_tag += 1;
            *tag = self.next_tag;
        }
        pages
    }
}

/// `pages` of `guest`'s attached image, each whole and as it was written.
async fn read(guest: &Guest, pages: std::ops::Range<u64>) -> Result<Image, Errno> {
    let bytes = guest.block_read(pages.start * PAGE, (pages.end - pages.start) * PAGE).await?;
    assert_eq!(bytes.len() as u64, (pages.end - pages.start) * PAGE);
    let read = bytes.chunks_exact(PAGE as usize).zip(pages).map(|(page, number)| {
        let tag = u64::from_le_bytes(page[..8].try_into().unwrap());
        assert!(page == page_of(tag), "page {number} is torn, or another's bytes");
        tag
    });
    Ok(read.collect())
}

async fn read_whole(guest: &Guest) -> Result<Image, Errno> {
    let mut image = Image::new();
    for from in (0..PAGES).step_by(256) {
        image.extend(read(guest, from..from + 256).await?);
    }
    Ok(image)
}

async fn write(
    guest: &Guest,
    pages: &BTreeMap<u64, u64>,
    size: Option<u64>,
    level: (bool, bool),
) -> Result<(), Errno> {
    let runs: Vec<_> = pages.iter().map(|(page, tag)| (page * PAGE, page_of(*tag))).collect();
    guest.block_commit(&runs, size, level).await
}

/// Writes and commits at the level drawn, noting each commit before it is asked for, as one not
/// answered may be made: until `commits` are done, if given, all uploaded, or something fails.
async fn write_on(guest: &Guest, asked: &Mutex<Asked>, commits: Option<u64>) -> Result<(), Errno> {
    let read_back = read_whole(guest).await?;
    asked.lock().unwrap().recovered(&read_back);
    for done in 0..commits.unwrap_or(u64::MAX) {
        if commits.is_none() && thread_rng().gen_ratio(1, 12) {
            // A commit of its own: the image let go of meanwhile may make it alone.
            let from = thread_rng().gen_range(0..PAGES - 8);
            let discarded = (from..from + thread_rng().gen_range(1..=8)).map(|page| (page, 0));
            let discarded: BTreeMap<u64, u64> = discarded.collect();
            asked.lock().unwrap().commit(&discarded);
            guest.block_discard(from * PAGE, discarded.len() as u64 * PAGE).await?;
        }
        let versioned = match commits.is_none() && thread_rng().gen_ratio(1, 30) {
            true => {
                let image = asked.lock().unwrap().now();
                Some((guest.make_version().await?, image))
            }
            false => None,
        };
        let level = match thread_rng().gen_range(0..4) {
            0 if commits.is_none() && versioned.is_none() => (false, false),
            1 if commits.is_none() && versioned.is_none() => (true, false),
            _ => (true, true),
        };
        let (pages, commit) = {
            let mut asked = asked.lock().unwrap();
            let pages = asked.next();
            asked.commit(&pages);
            (pages, asked.commits.len() - 1)
        };
        write(guest, &pages, None, level).await?;
        let now = {
            let mut asked = asked.lock().unwrap();
            if level == (true, true) {
                asked.uploaded = commit;
                asked.versions.extend(versioned);
            }
            asked.done += 1;
            asked.now()
        };
        if done % 8 == 0 {
            let from = thread_rng().gen_range(0..PAGES - 64);
            let part = read(guest, from..from + 64).await?;
            assert_eq!(part, now[from as usize..][..64], "read as it is written over");
        }
    }
    Ok(())
}

/// A guest with `cell`'s image attached, on the host this runs on, as soon as it can be: a version
/// of it if given.
async fn attached(cell: u64, version: Option<u64>) -> Guest {
    let id = CellId { tenant: 0, id: cell };
    let until = madsim::time::Instant::now() + TRIED_FOR;
    loop {
        let guest = guest().await;
        let opened = match version {
            Some(version) => guest.open_disk_version(id, version).await,
            None => guest.open_cell(id).await,
        };
        let failed = match opened {
            Ok(_) => match guest.block_attach().await {
                Ok(_) => return guest,
                Err(errno) => errno,
            },
            Err(errno) => errno,
        };
        guest.close();
        assert!(
            madsim::time::Instant::now() < until,
            "cell {cell} (version {version:?}) never opened: {failed:?}"
        );
        madsim::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Each version made reads as it was made.
async fn versions_read_as_made(cell: u64, versions: Vec<(u64, Arc<Image>)>) {
    for (version, made) in versions {
        let until = madsim::time::Instant::now() + TRIED_FOR;
        loop {
            let guest = attached(cell, Some(version)).await;
            let read = read_whole(&guest).await;
            guest.close();
            match read {
                Ok(image) => {
                    assert!(image == *made, "version {version} does not read as it was made");
                    break;
                }
                Err(errno) => assert!(
                    madsim::time::Instant::now() < until,
                    "version {version} never read: {errno:?}"
                ),
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// The bytes the bucket holds of `cell`.
async fn held(bucket: &ObjectBucket, cell: u64) -> u64 {
    let prefix = bucket_cell::layout::CellId { tenant: 0, id: cell }.prefix();
    let objects = bucket_cell::bucket::list(bucket, &prefix).await.unwrap();
    objects.iter().map(|object| object.size).sum()
}

/// The module's docs.
#[madsim::test]
async fn relocating_keeps_the_image_and_bounds_its_cell() {
    let (bucket, faults) = world();
    let (nodes, _roots) = hosts(2, &bucket);
    let _ended = super::Ended(nodes.iter().map(|node| node.id()).collect());
    let handle = madsim::runtime::Handle::current();
    let on = |host: usize| handle.get_node(nodes[host].id()).unwrap();
    let passes = {
        let bucket = bucket.clone();
        collector(&bucket).spawn(async move {
            for holder in 1..=u64::MAX {
                let after = thread_rng().gen_range(500..5000);
                madsim::time::sleep(Duration::from_millis(after)).await;
                collect_pass(&bucket, holder).await;
            }
        })
    };
    let manager = manager();

    faults.set(Odds::NONE);
    let made = manager.spawn(async {
        let made = CreateCellRequest {
            capacity: 64 << 20,
            kind: CellKind::Disk.into(),
            ..CreateCellRequest::default()
        };
        connect(1).await.create_cell(made).await.unwrap().into_inner().cell
    });
    let cell = made.await.unwrap();
    let first: Image = (1..=PAGES).collect();
    let asked = Arc::new(Mutex::new(Asked {
        commits: vec![Arc::new(first.clone())],
        uploaded: 0,
        versions: Vec::new(),
        done: 0,
        next_tag: PAGES,
        next_cold: 0,
    }));
    let filling = on(0).spawn(async move {
        let guest = attached(cell, None).await;
        let pages = (0..PAGES).zip(first).collect();
        write(&guest, &pages, Some(PAGES * PAGE), (true, true)).await.unwrap();
        guest.close();
    });
    filling.await.unwrap();
    faults.set(super::ODDS);

    let mut holder = 0;
    for round in 0..5 {
        let writing = {
            let asked = asked.clone();
            on(holder).spawn(async move {
                loop {
                    let guest = attached(cell, None).await;
                    let failed = write_on(&guest, &asked, None).await;
                    log::info!("writing cell {cell}, to go on: {failed:?}");
                    guest.close();
                }
            })
        };
        // Long enough for rounds of relocation, then at any moment of one or none.
        let done = asked.lock().unwrap().done + thread_rng().gen_range(20..150);
        let until = madsim::time::Instant::now() + 2 * TRIED_FOR;
        while asked.lock().unwrap().done < done && !writing.is_finished() {
            assert!(madsim::time::Instant::now() < until, "round {round}: writes go nowhere");
            madsim::time::sleep(Duration::from_millis(20)).await;
        }
        madsim::time::sleep(Duration::from_micros(thread_rng().gen_range(0..100_000))).await;
        if writing.is_finished() {
            writing.await.unwrap();
            unreachable!("it writes on until its host is killed");
        }
        kill_down(nodes[holder].id()).await;
        drop(writing);
        restart_host(nodes[holder].id()).await;
        if thread_rng().gen_bool(0.5) {
            holder = 1 - holder;
            let taken = manager.spawn(try_take(holder as u8 + 1, cell, round + 10));
            taken.await.unwrap().unwrap();
        }
    }

    faults.set(Odds::NONE);
    let versions = std::mem::take(&mut asked.lock().unwrap().versions);
    let dropped = versions.iter().map(|(version, _)| *version).collect();
    on(1 - holder).spawn(versions_read_as_made(cell, versions)).await.unwrap();
    let dropping = manager.spawn(async move {
        let dropping = DropVersionsRequest { tenant: 0, cell, versions: dropped };
        let until = madsim::time::Instant::now() + TRIED_FOR;
        // Refused as the guest below attaches: the cell is neither open nor free to be opened.
        while let Err(refused) =
            connect(holder as u8 + 1).await.drop_versions(dropping.clone()).await
        {
            assert!(madsim::time::Instant::now() < until, "versions never dropped: {refused:?}");
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    });

    // Every page written over, once at least, with nothing in the way.
    let relocated = local_cell::relocated_bytes();
    let writing = asked.clone();
    let written = on(holder).spawn(async move {
        let guest = attached(cell, None).await;
        write_on(&guest, &writing, Some(PAGES / COLD_WRITTEN + 80)).await.unwrap();
        guest
    });
    let guest = written.await.unwrap();
    dropping.await.unwrap();
    let until = madsim::time::Instant::now() + Duration::from_secs(1200);
    loop {
        let held = held(&bucket, cell).await;
        if held <= MOST_HELD {
            let relocated = local_cell::relocated_bytes() - relocated;
            log::info!(
                "cell {cell} holds {held} bytes of a {} byte image, {relocated} relocated",
                PAGES * PAGE
            );
            assert!(relocated > 0, "nothing was relocated");
            break;
        }
        assert!(
            madsim::time::Instant::now() < until,
            "the bucket holds {held} bytes of a {} byte image",
            PAGES * PAGE
        );
        madsim::time::sleep(Duration::from_secs(10)).await;
    }
    let last = asked.lock().unwrap().now();
    let image = on(holder).spawn(async move { read_whole(&guest).await.unwrap() });
    assert!(image.await.unwrap() == *last, "the image is not as last committed");
    passes.abort();
    let violations = bucket_cell::buggify::violations();
    assert!(violations.is_empty(), "{violations:?}");
}
