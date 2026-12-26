// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `cladefs-guest train --dev DEV`: the workload profile-guided optimization trains on
//! (`unkernel_pgo_profile`). The servers spend their guest's time in the kernel's file paths on
//! behalf of their clients, so this drives those paths the way they do: the ext4 of `DEV`, mounted
//! and grown to fill it, and several threads at once creating, writing, syncing, reading, listing,
//! renaming and removing files. It prints `TRAIN-OK` and powers the guest off when done.

use guest_disk::{GuestDisk, Options};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

const MOUNTPOINT: &str = "/mnt/train";
const THREADS: usize = 4;
const ROUNDS: usize = 24;
const FILES_PER_ROUND: usize = 16;
const CHUNK: usize = 64 << 10;

fn fail(what: &str, err: impl std::fmt::Display) -> ! {
    eprintln!("cladefs-guest train: {what}: {err}");
    std::process::exit(1);
}

/// One thread's share: its own directory, rounds of files written in chunks, synced, read back,
/// listed, renamed and removed.
fn churn(dir: &Path, seed: u8) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let chunk: Vec<u8> = (0..CHUNK).map(|i| (i as u8).wrapping_mul(31) ^ seed).collect();
    let mut back = vec![0u8; CHUNK];
    for round in 0..ROUNDS {
        let mut names = Vec::with_capacity(FILES_PER_ROUND);
        for n in 0..FILES_PER_ROUND {
            let path = dir.join(format!("f{round}-{n}"));
            let mut f = std::fs::File::create(&path)?;
            for _ in 0..=(n % 4) {
                f.write_all(&chunk)?;
            }
            if n % 4 == 0 {
                f.sync_all()?;
            }
            names.push(path);
        }
        for path in &names {
            let mut f = std::fs::File::open(path)?;
            f.read_exact(&mut back)?;
            if back != chunk {
                return Err(std::io::Error::other(format!("{} read back wrong", path.display())));
            }
            std::fs::metadata(path)?;
        }
        let listed = std::fs::read_dir(dir)?.count();
        if listed < FILES_PER_ROUND {
            return Err(std::io::Error::other(format!("{listed} entries listed")));
        }
        for (n, path) in names.iter().enumerate() {
            if n % 2 == 0 {
                let renamed = path.with_extension("old");
                std::fs::rename(path, &renamed)?;
                std::fs::remove_file(renamed)?;
            } else {
                std::fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

/// The workload, given its arguments (those after `cladefs-guest train`).
pub fn run(args: impl IntoIterator<Item = String>) {
    let mut args = args.into_iter();
    let dev = match (args.next().as_deref(), args.next()) {
        (Some("--dev"), Some(dev)) => PathBuf::from(dev),
        _ => {
            eprintln!("usage: cladefs-guest train --dev DEV");
            std::process::exit(2);
        }
    };
    guest_disk::prepare().unwrap_or_else(|e| fail("prepare", e));
    let options = Options { dax: false, discard: false, read_only: false };
    let disk =
        GuestDisk::mount(&dev, Path::new(MOUNTPOINT), options).unwrap_or_else(|e| fail("mount", e));
    disk.grow().unwrap_or_else(|e| fail("grow", e));

    let threads: Vec<_> = (0..THREADS)
        .map(|t| {
            std::thread::spawn(move || churn(&Path::new(MOUNTPOINT).join(format!("t{t}")), t as u8))
        })
        .collect();
    for thread in threads {
        match thread.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => fail("workload", e),
            // Panic payload is opaque `Box<dyn Any>`; `fail()` terminates the guest non-zero.
            Err(_panic) => fail("workload", "a thread panicked"),
        }
    }
    disk.unmount().unwrap_or_else(|e| fail("unmount", e));
    println!("TRAIN-OK");
}
