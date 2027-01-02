// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a cell is, which a hand-over's source says before anything else of it: the files that go over
//! don't, as each daemon has what its cells are in its own memory alone ([`Described`]).

use super::*;
use bucket_cell::cell::Kind;
use cladefs_core::host_cell::BLOCK_SIZE;
use local_cell::{Described, Description};

/// Whether a cell of `kind` moves between hosts: a persistent one of a VM's memory has no writer.
pub(super) fn may_move(kind: Option<Kind>, ephemeral: bool) -> bool {
    match kind {
        Some(Kind::Disk | Kind::Sqlite) => true,
        Some(Kind::Memory) => ephemeral,
        None => false,
    }
}

/// What the source says of the cell in the directory at `path`: refused of one that doesn't move.
pub(super) fn said(d: &Daemon, path: &Path) -> Result<CellDescription, Status> {
    let cell = d.host.local().whole_cell_at(path).map_err(failed)?;
    let kind = cell.kind.filter(|&kind| may_move(Some(kind), cell.ephemeral)).ok_or_else(stale)?;
    Ok(CellDescription { capacity: cell.capacity, kind: kind.name().to_owned() })
}

/// What the cell of `p` is on this host, its target, by what its source `said`: placed where the plan
/// has it, and kept in this host's bucket.
pub(super) fn described(d: &Daemon, p: &Plan, said: &CellDescription) -> Result<Described, Status> {
    let (capacity, kind) = checked(said, p.is_ephemeral())?;
    let configured = cladefs_core::bucket::Host::from_host(&d.host)
        .map_err(|refused| failed(anyhow::Error::msg(refused)))?;
    let description = Description { block_size: BLOCK_SIZE, capacity, cell: p.cell };
    let token = match p.mode {
        Mode::Persistent { target_token, .. } => Some(target_token),
        Mode::Ephemeral { .. } => None,
    };
    let kept = Described::kept(description, &configured.bucket, kind);
    Ok(Described { token, ephemeral: p.is_ephemeral(), ..kept })
}

/// The capacity and the kind that `said`, from a peer, gives a cell, `ephemeral` or not: refused unless
/// such a cell may be, and may move.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn checked(said: &CellDescription, ephemeral: bool) -> Result<(u64, Kind), Status> {
    let kind = Kind::named(&said.kind).filter(|&kind| may_move(Some(kind), ephemeral));
    match kind {
        Some(kind) if said.capacity >= u64::from(BLOCK_SIZE) => Ok((said.capacity, kind)),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// A peer may say anything of a cell: what one that moves is, is taken as it was said, and
        /// anything else refused (`EINVAL`).
        #[test]
        fn a_cell_is_what_its_source_says_or_is_refused(
            capacity in prop_oneof![
                Just(0), Just(1), Just(4095), Just(4096), Just(4097), Just(u64::MAX), any::<u64>()
            ],
            kind in prop_oneof![
                prop::sample::select(vec!["disk", "sqlite", "memory", "", "Disk", "disk\0"])
                    .prop_map(str::to_owned),
                any::<String>(),
            ],
            ephemeral in any::<bool>(),
        ) {
            let moves = match kind.as_str() {
                "disk" | "sqlite" => true,
                "memory" => ephemeral,
                _ => false,
            };
            match checked(&CellDescription { capacity, kind: kind.clone() }, ephemeral) {
                Ok((taken, of)) => {
                    prop_assert!(moves && capacity >= 4096, "took {capacity} of {kind:?}");
                    prop_assert_eq!((taken, of.name()), (capacity, kind.as_str()));
                }
                Err(refused) => {
                    prop_assert!(!moves || capacity < 4096, "refused {capacity} of {kind:?}");
                    prop_assert_eq!(crate::control::errno(&refused), Some(Errno::EINVAL));
                }
            }
        }
    }
}
