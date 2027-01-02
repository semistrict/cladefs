// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A persistent cell's index ([`CellIndex`]) on its way from a hand-over's source to its target: before
//! the files that it is of, which say nothing of the cell without it.

use super::*;
use local_cell::{CellIndex, LocalPunchTail};

/// The bytes of an encoded index that one message has at most.
const AT_ONCE: usize = PIECE;

/// The bytes of an encoded index at most: of more segments and extents than a host's disk may hold of a
/// cell that its bucket lacks.
pub(super) const MOST: usize = 16 << 20;

/// The bytes that `index` is sent as.
pub(super) fn encoded(index: &CellIndex) -> Vec<u8> {
    let punched = index.punched.as_ref();
    peers::proto::CellIndex {
        start: index.start,
        next: index.next,
        segments: index.segments.clone(),
        extents: index.extents.clone(),
        punched_through: punched.map(|tail| tail.punched_through_commit),
        punched: punched
            .iter()
            .flat_map(|tail| tail.punched_extents.iter().map(|extent| extent.sequence))
            .collect(),
    }
    .encode_to_vec()
}

/// The index of `cell` that `bytes`, from a peer, are ([`encoded`]): refused unless it may be one.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(super) fn decoded(cell: CellId, bytes: &[u8]) -> Result<CellIndex, Status> {
    let refused =
        |why: String| Status::invalid_argument(format!("the index of cell {cell}: {why}"));
    let sent = peers::proto::CellIndex::decode(bytes).map_err(|err| refused(err.to_string()))?;
    let peers::proto::CellIndex { start, next, segments, extents, punched_through, punched } = sent;
    if !punched.is_sorted_by(|a, b| a < b) || punched.is_empty() != punched_through.is_none() {
        return Err(refused("the extents punched out of it".to_owned()));
    }
    let extent = |sequence| extent_device::ExtentId { cell: cell.id, sequence };
    let punched = punched_through.map(|through| LocalPunchTail {
        punched_through_commit: through,
        punched_extents: punched.into_iter().map(extent).collect(),
    });
    let index = CellIndex { start, next, segments, extents, punched };
    index.check().map_err(|err| refused(format!("{err:#}")))?;
    Ok(index)
}

/// Has `hash` go on with the index encoded as `bytes`, before the files that it is of.
pub(super) fn digested(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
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

    proptest! {
        /// An index comes as it was sent; and whatever else comes is refused, or is an index that may
        /// be one.
        #[test]
        fn indexes_come_as_they_were_sent(
            start in proptest::option::of(any::<u64>()),
            segments in numbers(1 << 40),
            extents in numbers(u64::MAX),
            punched in proptest::option::of((1..u64::MAX, numbers(u64::MAX))),
            flip in proptest::option::of((any::<proptest::sample::Index>(), 1u8..)),
        ) {
            let punched = punched.filter(|(_, extents)| !extents.is_empty()).map(|(through, extents)| {
                LocalPunchTail {
                    punched_through_commit: through,
                    punched_extents: extents
                        .into_iter()
                        .map(|sequence| extent_device::ExtentId { cell: CELL.id, sequence })
                        .collect(),
                }
            });
            let next = segments.last().map_or(0, |last| last + 1);
            let index = CellIndex { start, next, segments, extents, punched };
            let mut bytes = encoded(&index);
            match flip {
                Some((at, bits)) if !bytes.is_empty() => {
                    let at = at.index(bytes.len());
                    bytes[at] ^= bits;
                    if let Ok(other) = decoded(CELL, &bytes) {
                        prop_assert!(other.check().is_ok());
                        prop_assert_eq!(decoded(CELL, &encoded(&other)).unwrap(), other);
                    }
                }
                _ => prop_assert_eq!(decoded(CELL, &bytes).unwrap(), index),
            }
        }
    }
}
