// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's index ([`Index`]) on its way from a hand-over's source to its target: before the files that
//! it is of, which say nothing of the cell without it.

use super::*;
use extent_device::ExtentId;
use local_cell::{CellIndex, EphemeralIndex, Index, Punched, Run};
use peers::proto;

/// The bytes of an encoded index that one message has at most.
const AT_ONCE: usize = PIECE;

/// The bytes of an encoded index at most: of more segments and extents than a host's disk may hold of a
/// cell that its bucket lacks.
pub(super) const MOST: usize = 64 << 20;

/// The bytes that `index` is sent as.
pub(super) fn encoded(index: &Index) -> Vec<u8> {
    match index {
        Index::Kept(index) => kept(index).encode_to_vec(),
        Index::Ephemeral(index) => ephemeral(index).encode_to_vec(),
    }
}

fn kept(index: &CellIndex) -> proto::CellIndex {
    let CellIndex { start, next, segments, extents, punched } = index;
    let of = punched.iter().flat_map(|punched| &punched.extents);
    proto::CellIndex {
        start: *start,
        next: *next,
        segments: segments.clone(),
        extents: extents.clone(),
        punched_through: punched.as_ref().map(|punched| punched.through),
        punched: of.map(|extent| extent.sequence).collect(),
    }
}

fn ephemeral(index: &EphemeralIndex) -> proto::EphemeralCellIndex {
    let EphemeralIndex { committed, next, extents, freed, root, next_sequence, spent, capacity } =
        index;
    let runs = |field: fn(&Run) -> u64| extents.iter().map(field).collect();
    proto::EphemeralCellIndex {
        committed: *committed,
        next: *next,
        extents: runs(|run| run.sequence),
        segments: runs(|run| run.segment),
        offsets: runs(|run| run.offset),
        lens: runs(|run| run.len),
        freed_cells: freed.iter().map(|extent| extent.cell).collect(),
        freed: freed.iter().map(|extent| extent.sequence).collect(),
        root: root.clone(),
        next_sequence: *next_sequence,
        spent_from: spent.iter().map(|&(from, _)| from).collect(),
        spent_to: spent.iter().map(|&(_, to)| to).collect(),
        capacity: *capacity,
    }
}

/// The index of `cell`, `is_ephemeral` or not, that `bytes`, from a peer, are ([`encoded`]): refused
/// unless it may be one.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(super) fn decoded(cell: CellId, is_ephemeral: bool, bytes: &[u8]) -> Result<Index, Status> {
    let index = match is_ephemeral {
        false => proto::CellIndex::decode(bytes)
            .map_err(anyhow::Error::from)
            .and_then(|sent| kept_from(cell, sent).map(Index::Kept)),
        true => proto::EphemeralCellIndex::decode(bytes)
            .map_err(anyhow::Error::from)
            .and_then(|sent| ephemeral_from(sent).map(Index::Ephemeral)),
    };
    let index = index.and_then(|index| index.check().map(|()| index));
    index.map_err(|why| Status::invalid_argument(format!("the index of cell {cell}: {why:#}")))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn kept_from(cell: CellId, sent: proto::CellIndex) -> anyhow::Result<CellIndex> {
    let proto::CellIndex { start, next, segments, extents, punched_through, punched } = sent;
    let ordered = punched.is_sorted_by(|a, b| a < b);
    anyhow::ensure!(
        ordered && punched.is_empty() == punched_through.is_none(),
        "the extents punched out of it"
    );
    let extent = |sequence| ExtentId { cell: cell.id, sequence };
    let punched = punched_through
        .map(|through| Punched { through, extents: punched.into_iter().map(extent).collect() });
    Ok(CellIndex { start, next, segments, extents, punched })
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn ephemeral_from(sent: proto::EphemeralCellIndex) -> anyhow::Result<EphemeralIndex> {
    let proto::EphemeralCellIndex {
        committed,
        next,
        extents,
        segments,
        offsets,
        lens,
        freed_cells,
        freed,
        root,
        next_sequence,
        spent_from,
        spent_to,
        capacity,
    } = sent;
    let even = [&segments, &offsets, &lens].iter().all(|of| of.len() == extents.len())
        && freed_cells.len() == freed.len()
        && spent_from.len() == spent_to.len();
    anyhow::ensure!(even, "lists of other lengths than what they are of");
    let places = segments.into_iter().zip(offsets).zip(lens);
    let extents = extents.into_iter().zip(places);
    let extents = extents
        .map(|(sequence, ((segment, offset), len))| Run { sequence, segment, offset, len })
        .collect();
    let freed = freed_cells.into_iter().zip(freed);
    let freed = freed.map(|(cell, sequence)| ExtentId { cell, sequence }).collect();
    let spent = spent_from.into_iter().zip(spent_to).collect();
    Ok(EphemeralIndex { committed, next, extents, freed, root, next_sequence, spent, capacity })
}

/// Sends the index encoded as `bytes` to `tx`.
pub(super) async fn send(tx: &Sender, bytes: &[u8]) -> Result<(), Status> {
    for piece in bytes.chunks(AT_ONCE) {
        let chunk = CellTailChunk { index: piece.to_vec(), ..Default::default() };
        tx.send(Ok(chunk)).await.map_err(|_| stale())?;
    }
    Ok(())
}

/// An index coming from a peer, piece by piece.
#[derive(Default)]
pub(super) struct Coming(Vec<u8>);

impl Coming {
    /// Takes the next piece.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(super) fn take(&mut self, piece: &[u8]) -> Result<(), Status> {
        if piece.len() > AT_ONCE || self.0.len().checked_add(piece.len()).is_none_or(|n| n > MOST) {
            return Err(Status::invalid_argument(format!(
                "a cell's index of more than {MOST} bytes"
            )));
        }
        self.0.extend_from_slice(piece);
        Ok(())
    }

    /// All of it.
    pub(super) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const CELL: CellId = CellId { tenant: 3, id: 9 };

    fn numbers(most: u64) -> impl Strategy<Value = Vec<u64>> {
        proptest::collection::btree_set(0..most, 0..8).prop_map(|set| set.into_iter().collect())
    }

    fn kept() -> impl Strategy<Value = CellIndex> {
        (
            proptest::option::of(any::<u64>()),
            numbers(1 << 40),
            numbers(u64::MAX),
            proptest::option::of((1..u64::MAX, numbers(u64::MAX))),
        )
            .prop_map(|(start, segments, extents, punched)| {
                let punched = punched.filter(|(_, extents)| !extents.is_empty());
                let extent = |sequence| ExtentId { cell: CELL.id, sequence };
                let punched = punched.map(|(through, extents)| Punched {
                    through,
                    extents: extents.into_iter().map(extent).collect(),
                });
                let next = segments.last().map_or(0, |last| last + 1);
                CellIndex { start, next, segments, extents, punched }
            })
    }

    fn ephemeral() -> impl Strategy<Value = EphemeralIndex> {
        let runs = proptest::collection::vec((0..4u64, 1..1u64 << 30), 0..8);
        let freed =
            (0..3u64, any::<u64>()).prop_map(|(cell, sequence)| ExtentId { cell, sequence });
        let freed = proptest::collection::btree_set(freed, 0..8);
        (any::<(u64, u64)>(), runs, freed, any::<Vec<u8>>(), numbers(1 << 40)).prop_map(
            |((committed, capacity), runs, freed, root, bounds)| {
                // One after another, in segments in any order.
                let run = |(sequence, (segment, len))| Run {
                    sequence,
                    segment,
                    offset: sequence << 30,
                    len,
                };
                let extents: Vec<Run> = (1..).zip(runs).map(run).collect();
                let spent: Vec<_> = bounds.chunks_exact(2).map(|pair| (pair[0], pair[1])).collect();
                let next_sequence = spent.last().map_or(0, |&(_, to)| to).max(9);
                let freed = freed.into_iter().collect();
                EphemeralIndex {
                    committed,
                    next: 4,
                    extents,
                    freed,
                    root,
                    next_sequence,
                    spent,
                    capacity,
                }
            },
        )
    }

    fn index() -> impl Strategy<Value = Index> {
        prop_oneof![kept().prop_map(Index::Kept), ephemeral().prop_map(Index::Ephemeral)]
    }

    proptest! {
        /// An index comes as it was sent; and whatever else comes is refused, or is an index that may
        /// be one.
        #[test]
        fn indexes_come_as_they_were_sent(
            index in index(),
            flip in proptest::option::of((any::<proptest::sample::Index>(), 1u8..)),
        ) {
            let is_ephemeral = matches!(index, Index::Ephemeral(_));
            let decoded = |bytes: &[u8]| decoded(CELL, is_ephemeral, bytes);
            let mut bytes = encoded(&index);
            match flip {
                Some((at, bits)) if !bytes.is_empty() => {
                    let at = at.index(bytes.len());
                    bytes[at] ^= bits;
                    if let Ok(other) = decoded(&bytes) {
                        prop_assert!(other.check().is_ok());
                        prop_assert_eq!(decoded(&encoded(&other)).unwrap(), other);
                    }
                }
                _ => prop_assert_eq!(decoded(&bytes).unwrap(), index),
            }
        }
    }
}
