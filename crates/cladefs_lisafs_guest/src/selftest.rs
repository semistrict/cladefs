// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `lisafsd --selftest SPEC`: what a test has the guest do on the mounted disk before it is served.
//!
//! - `MODE:SUBDIR:SEED:OPS`: the stress of [`crate::file_stress`], in a directory of the disk's.
//! - `inode-tables`: waits for ext4 to have zeroed the inode tables a growth added.

use crate::file_stress::{self, FileModel, StressConfig, StressReport};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fmt, fs, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The directed cases and a round of the model.
    Run,
    /// What `Run` left there.
    Verify,
    /// A round of the model alone.
    ModelRun,
    /// What `ModelRun` left there.
    ModelVerify,
}

/// One of a test's requests.
#[derive(Clone, Debug)]
pub enum Selftest {
    Stress(Stress),
    InodeTables,
}

/// One stress, or the verifying of what one left.
#[derive(Clone, Debug)]
pub struct Stress {
    mode: Mode,
    subdir: String,
    seed: u64,
    ops: usize,
}

impl Selftest {
    pub fn parse(spec: &str) -> Option<Self> {
        match spec {
            "inode-tables" => Some(Self::InodeTables),
            _ => Stress::parse(spec).map(Self::Stress),
        }
    }

    /// Runs it on the disk mounted at `root`.
    pub fn run(&self, root: &Path) -> io::Result<()> {
        match self {
            Self::Stress(stress) => stress.run(root),
            Self::InodeTables => wait_for_inode_tables(),
        }
    }
}

impl fmt::Display for Selftest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stress(Stress { mode, subdir, seed, ops }) => {
                write!(f, "{mode:?} {subdir} seed={seed:#x} ops={ops}")
            }
            Self::InodeTables => f.write_str("inode-tables"),
        }
    }
}

impl Stress {
    /// `MODE:SUBDIR:SEED:OPS`, the seed in decimal or `0x` hexadecimal.
    fn parse(spec: &str) -> Option<Self> {
        let mut parts = spec.split(':');
        let mode = match parts.next()? {
            "run" => Mode::Run,
            "verify" => Mode::Verify,
            "model-run" => Mode::ModelRun,
            "model-verify" => Mode::ModelVerify,
            _ => return None,
        };
        let subdir = parts.next()?;
        if subdir.is_empty() || matches!(subdir, "." | "..") || subdir.contains('/') {
            return None;
        }
        let seed = parts.next()?;
        let seed = match seed.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16),
            None => seed.parse(),
        };
        let ops = parts.next()?.parse();
        match (seed, ops, parts.next()) {
            (Ok(seed), Ok(ops), None) => Some(Self { mode, subdir: subdir.to_owned(), seed, ops }),
            _ => None,
        }
    }

    fn run(&self, root: &Path) -> io::Result<()> {
        let dir = root.join(&self.subdir);
        let cfg = StressConfig::unkernel(self.seed, self.ops);
        let rounds = [(self.seed, self.ops)];
        match self.mode {
            Mode::Run => file_stress::run_full_suite(&dir, &cfg).map(|_report| ()),
            Mode::Verify => file_stress::verify_full_suite(&dir, &cfg, &rounds),
            Mode::ModelRun => FileModel::new(cfg).run_round(
                &dir,
                self.seed,
                self.ops,
                true,
                &mut StressReport::default(),
            ),
            Mode::ModelVerify => FileModel::replay_rounds(cfg, &rounds).verify_on_disk(&dir),
        }
    }
}

/// Waits for `ext4lazyinit`, the thread that zeroes the inode tables a growth added, to be done.
/// It rests after each table for ten times as long as the zeroing took.
fn wait_for_inode_tables() -> io::Result<()> {
    const PATIENCE: Duration = Duration::from_secs(120);

    let since = Instant::now();
    while lazy_init_runs()? {
        if since.elapsed() > PATIENCE {
            return Err(io::Error::other("ext4 is still zeroing inode tables"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn lazy_init_runs() -> io::Result<bool> {
    for entry in fs::read_dir("/proc")? {
        match fs::read_to_string(entry?.path().join("comm")) {
            Ok(comm) if comm.trim_end() == "ext4lazyinit" => return Ok(true),
            // Not a process's directory, or one that ended since, is no thread of ext4's.
            Ok(_) | Err(_) => {}
        }
    }
    Ok(false)
}
