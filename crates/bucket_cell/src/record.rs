// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what made a cell, which is what it is ([`Made`]), and what that allows, asked of its
//! head ([`Head`], doc-7, Layout; TASK-160.14, TASK-515): whether a writer takes it, whether the
//! collector removes it once dead, how its fork's reference retires.
//!
//! Every change of a head goes through [`crate::lifecycle`]'s one transition, or a writer's swap.

use crate::Error;
use crate::layout::{Head, Origin};
use formats::TypeFingerprint;
use serde::{Deserialize, Serialize};

/// What made a cell, and so what it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub enum Made {
    /// A cell of no parent, which its first writer made ([`crate::head::take`]).
    Root,
    /// A cell a deletion found no head of, a fork's child before its head or no cell
    /// ([`crate::lifecycle::delete`], [`crate::lifecycle::delete_fork`]): deleted from the first.
    #[default]
    Own,
    /// A fork of a version, naming the origin the version names as its own, until the fork is made
    /// ([`crate::lifecycle::fork_version`]): until then it holds nothing, and nothing relies on it.
    /// The collector gives it up once its cell's head names the version no more
    /// ([`crate::lifecycle::abandon`]).
    Forking { origin: Origin, version: u64 },
    /// cladefs: a fork of a version, made: what [`Made::Forking`] becomes, given its head by its
    /// own host alone, and its reference, written before it was made, by that host alone
    /// (TASK-455). So, of an ID an allocator gave it, deleted, it goes with its cell
    /// ([`Head::removable`]), and its reference retires unmarked ([`Head::retires_unmarked`]).
    Clone(Origin),
}

impl Made {
    /// The cell it was forked from, and the segment of that cell's at whose end, if any.
    pub fn origin(self) -> Option<Origin> {
        match self {
            Self::Root | Self::Own => None,
            Self::Clone(origin) | Self::Forking { origin, .. } => Some(origin),
        }
    }
}

impl Head {
    /// The cell it was forked from, and the segment of that cell's at whose end, if any.
    pub fn origin(&self) -> Option<Origin> {
        self.made.origin()
    }

    /// The version it is being forked from, until the fork is made ([`Made::Forking`]).
    pub fn forking(&self) -> Option<u64> {
        match self.made {
            Made::Forking { version, .. } => Some(version),
            _ => None,
        }
    }

    /// Whether it is the head of the child of the fork whose child's owner is `owner`. Any other
    /// is another cell's, whose ID the fork was given (TASK-79.82).
    pub fn is_child_of(&self, owner: u64) -> bool {
        self.made != Made::Root && self.owner == owner
    }

    /// Whether a writer may take the cell, and if not why: not once it is deleted; nor a fork of
    /// a version not yet made, which holds nothing and may be given up on.
    pub fn writable(&self) -> Result<(), Error> {
        if self.transfer.is_some() || self.ephemeral_owner.is_some() {
            return Err(Error::Stale);
        }
        if self.deleted() {
            return Err(Error::Deleted);
        }
        match self.made {
            Made::Forking { .. } => Err(Error::NoCell),
            _ => Ok(()),
        }
    }

    /// cladefs: whether the collector may remove it, with its cell, the cell dead: deleted, a
    /// root's or a clone's made ([`Made::Clone`]), heads their makers alone make, once, of IDs an
    /// allocator gave (doc-7, Object IDs; TASK-455). Any other stays for good: a deletion's of a
    /// cell it found none of ([`Made::Own`]), which may be a fork's child whose head is yet to
    /// land, a dead host's; and a clone's never made, whose host may yet write its reference.
    pub fn removable(&self) -> bool {
        self.deleted() && matches!(self.made, Made::Root | Made::Clone(_))
    }

    /// cladefs: whether the reference of its fork, its cell deleted, is retired unmarked: a
    /// clone's made by its host alone, its one writer, which wrote it before it made the clone
    /// (TASK-455, board 6020). One never made stays marked, as its host may yet write its reference.
    pub fn retires_unmarked(&self) -> bool {
        matches!(self.made, Made::Clone(_))
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::layout::{FORMAT, Record, test_cell};

    /// A taking record says its format first: one of another format, newer or older, is refused,
    /// naming it, whatever follows, which this format doesn't read (TASK-141.2, TASK-165.3).
    #[test]
    fn records_of_other_formats_are_refused() {
        let record = Record::of(&Head::of(Made::Own, 7));
        let bytes = record.encode().unwrap();
        let cell = test_cell(3);
        assert_eq!(&bytes[..4], &FORMAT.current.to_le_bytes());
        assert_eq!(Record::decode(cell, &bytes), Ok(record));
        let trailing = [&bytes[..], &[0]].concat();
        assert!(matches!(Record::decode(cell, &trailing), Err(Error::Corrupt(_))));
        assert!(matches!(Record::decode(cell, &bytes[..3]), Err(Error::Corrupt(_))));
        for format in (0..FORMAT.oldest).chain([FORMAT.current + 1, u32::MAX]) {
            let other = [&format.to_le_bytes()[..], b"what another format holds"].concat();
            assert_eq!(Record::decode(cell, &other), Err(Error::Format { cell, format }));
        }
    }

    /// Every reader, and the collector, refuses by name a cell whose record is of another format,
    /// and leaves its objects as they are.
    #[test]
    fn a_cell_of_another_format_is_refused_by_all_readers_and_the_collector() {
        use crate::bucket::Bucket as _;
        use crate::object_bucket::ObjectBucket;
        use futures::executor::block_on;
        use std::sync::Arc;

        block_on(async {
            let bucket = ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "");
            crate::gates::ensure_formatted(&bucket).await.unwrap();
            let (cell, format) = (test_cell(38), FORMAT.oldest - 1);
            let mut old = Record::of(&Head::of(Made::Own, 7)).encode().unwrap();
            old[..4].copy_from_slice(&format.to_le_bytes());
            crate::bucket::create(&bucket, &crate::layout::head(cell), old).await.unwrap();
            let before = bucket.list("").await.unwrap();

            let expected = Error::Format { cell, format };
            assert_eq!(crate::head::get(&bucket, cell).await, Err(expected.clone()));
            let read = crate::head::read(&bucket, cell).await.unwrap();
            assert_eq!(read.head(), Err(expected.clone()));
            assert_eq!(crate::states::trusted(&bucket, cell).await, Err(expected.clone()));
            assert_eq!(
                crate::states::read_trusted(&bucket, cell).await.unwrap_err(),
                expected.clone()
            );
            assert_eq!(crate::lifecycle::delete(&bucket, cell, 1, 1).await, Err(expected.clone()));
            assert_eq!(
                crate::collector::Collector::new().collect_cell(&bucket, cell, 1).await,
                Err(expected)
            );
            assert_eq!(bucket.list("").await.unwrap(), before);
        });
    }

    /// What a cell of another format left, its record gone, is refused and left as it is, its states
    /// beside so many prefixes that a listing says them on a later page (review 1635).
    #[test]
    fn what_a_cell_of_another_format_left_is_refused_by_the_collector() {
        use crate::bucket::{self, Bucket as _, LIST_PAGE};
        use crate::layout::{self, EpochState, state, states_of};
        use crate::object_bucket::ObjectBucket;
        use futures::executor::block_on;
        use std::sync::Arc;

        block_on(async {
            let bucket = ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "");
            crate::gates::ensure_formatted(&bucket).await.unwrap();
            let (cell, format) = (test_cell(39), FORMAT.oldest - 1);
            let mut old = layout::encode(&EpochState::of(&Head::of(Made::Own, 7), 1, 0));
            old[..4].copy_from_slice(&format.to_le_bytes());
            bucket::create(&bucket, &state(cell, 1, 0), old).await.unwrap();
            for n in 0..=LIST_PAGE {
                let beside = format!("{}!{n}/x", states_of(cell, 1));
                bucket::create(&bucket, &beside, Vec::new()).await.unwrap();
            }
            let before = bucket.list("").await.unwrap();
            let collected = crate::collector::Collector::new().collect_cell(&bucket, cell, 1).await;
            assert_eq!(collected, Err(Error::Format { cell, format }));
            assert_eq!(bucket.list("").await.unwrap(), before);
        });
    }
}
