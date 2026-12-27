// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's hand-over in the bucket, by two writes of its head: its source [`reserve`]s it for the
//! target, and [`resolve`] decides whose it is, for either to ask. Both kinds of cell move so, and
//! differ in what names whose they are alone: a placement's holder and token, or a host's
//! incarnation. While a cell is reserved no other write takes, ends or places it. Silence is never
//! evidence of an abort: only the head says how a hand-over ended.

use super::*;
use layout::{Decision, Transfer};

/// A cell as its source holds it, and what will name it its target's: the holder and the token of
/// the target's placement, or, of an ephemeral cell, the target's incarnation and no token.
pub struct Offer {
    pub cell: CellId,
    pub source: Held,
    pub holder: u64,
    pub token: u64,
}

/// Reserves a cell for the target of hand-over `id`, the source's writer closed. On an ambiguous
/// error, end `id` by [`resolve`], and never reserve again against a new version of the head.
pub async fn reserve(bucket: &impl Bucket, id: [u8; 16], offer: &Offer) -> Result<Held, Error> {
    let head = &offer.source.head;
    if head.transfer.is_some() {
        return Err(Error::Stale);
    }
    let cell = (offer.cell.id, head.swaps);
    let transfer = Transfer::new(id, vec![cell], offer.holder, offer.token);
    let next = Head { transfer: Some(transfer), ..head.clone() };
    swap(bucket, offer.cell, &offer.source, next).await
}

async fn held(bucket: &impl Bucket, cell: CellId) -> Result<Held, Error> {
    read(bucket, cell).await?.into_held()?.ok_or(Error::NoCell)
}

/// Decides hand-over `id` of `cell`, unless it is decided already, and gives the cell to whom it is
/// decided for, all in one write. Returns the decision that stands, with the head as it leaves it;
/// none if the cell is not reserved: whoever asks reads from the head how `id` ended, if it ever
/// began. Fails with [`Error::Stale`] if another hand-over reserves the cell.
///
/// To accept, the target has the whole cell on its disk, synced. To abort takes nothing: the target
/// can't accept from then on.
///
/// A build before 2026-12-28 wrote the decision first, and gave the cell away by another write. If
/// it accepted, only the target, who asks to accept, makes that write: until the target has seen the
/// reservation, nothing else tells it that what it staged is the cell. Whoever asks to abort finds
/// the cell reserved still, and accepted.
///
/// Such a build may have reserved several cells by one hand-over, too, whose decision the first has
/// for all. None does any more, and this fails with [`Error::Stale`] for those: that build ends
/// them.
pub async fn resolve(
    bucket: &impl Bucket,
    cell: CellId,
    id: [u8; 16],
    decision: Decision,
) -> Result<(Option<Decision>, Head), Error> {
    let mut fenced = false;
    loop {
        let old = held(bucket, cell).await?;
        let Some(transfer) = &old.head.transfer else { return Ok((None, old.head)) };
        if transfer.group() != id || !transfer.alone() {
            return Err(Error::Stale);
        }
        let decision = match (transfer.decision(), decision) {
            (Some(Decision::Accept), Decision::Abort) => {
                return Ok((Some(Decision::Accept), old.head));
            }
            (Some(decided), _) => decided,
            (None, asked) => asked,
        };
        match settle(bucket, cell, &old, transfer, decision).await {
            Ok(head) => return Ok((Some(decision), head)),
            // Another write came first: the other host's decision, or the source's last progress.
            Err(Error::Fenced) if !fenced => fenced = true,
            Err(err) => return Err(err),
        }
    }
}

async fn settle(
    bucket: &impl Bucket,
    cell: CellId,
    old: &Held,
    transfer: &Transfer,
    decision: Decision,
) -> Result<Head, Error> {
    let mut next = Head { transfer: None, ..old.head.clone() };
    if decision == Decision::Accept {
        if next.ephemeral_owner.is_some() {
            next.ephemeral_owner = Some(transfer.target_incarnation());
            next.token = 0;
        } else {
            let (holder, token) = transfer.target();
            next.epoch = next.epoch.checked_add(1).ok_or(Error::Stale)?;
            next.holder = holder;
            next.token = token;
            // Preserve `next.wal_peer` across handover Accept (review #1540 #6492) so the backup
            // peer continues protecting un-uploaded commits until the destination uploads and
            // clears `wal_peer` (`upload_before_clear`).
        }
    }
    let settled = write_record(bucket, cell, &old.read(), next, true).await.map_err(swap_error)?;
    Ok(settled.head)
}

/// Leaves the reservation of `cell` as a build before 2026-12-28 that stopped half-way did: decided,
/// the cell given to nobody yet.
#[cfg(any(test, feature = "testing"))]
pub async fn leave_decided(
    bucket: &impl Bucket,
    cell: CellId,
    decision: Decision,
) -> Result<(), Error> {
    let old = held(bucket, cell).await?;
    let transfer = old.head.transfer.as_ref().ok_or(Error::Stale)?.decided(decision);
    let next = Head { transfer: Some(transfer), ..old.head.clone() };
    write_record(bucket, cell, &old.read(), next, true).await.map_err(swap_error)?;
    Ok(())
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::object_bucket::ObjectBucket;
    use std::sync::Arc;

    const DECISIONS: [Decision; 2] = [Decision::Abort, Decision::Accept];

    fn bucket() -> ObjectBucket {
        ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "")
    }

    #[tokio::test]
    async fn a_persistent_cells_hand_over_moves_its_placement_or_nothing() {
        for (decision, kind) in
            DECISIONS.into_iter().flat_map(|d| [(d, Kind::Disk), (d, Kind::Sqlite)])
        {
            // As this build leaves the head, and as one before did that crashed once it had decided.
            for decided_before in [false, true] {
                let bucket = bucket();
                let cell = layout::test_cell(1);
                crate::lifecycle::create(&bucket, cell, 1).await.unwrap();
                let taking = Taking {
                    holder: 1,
                    token: 20,
                    kind: Some(kind),
                    level: Some(layout::Fsync::Wal),
                    peer_wal_enabled: true,
                    ..Taking::default()
                };
                let found = read(&bucket, cell).await.unwrap();
                let source = take(&bucket, cell, found, &taking).await.unwrap();
                let peer = layout::WalPeer {
                    epoch: source.head.epoch,
                    incarnation: layout::new_wal_uuid_v7(),
                    addr: "127.0.0.1:7070".into(),
                };
                let attached = Head { wal_peer: Some(peer), ..source.head.clone() };
                let source = swap(&bucket, cell, &source, attached).await.unwrap();
                let old = source.head.clone();

                let id = [7; 16];
                let offer = Offer { cell, source, holder: 101, token: 21 };
                reserve(&bucket, id, &offer).await.unwrap();
                let source_counts = || crate::states::count(&bucket, cell, (old.epoch, old.holder));
                source_counts().await.unwrap();
                let another = resolve(&bucket, cell, [8; 16], decision).await;
                assert!(matches!(another, Err(Error::Stale)), "another hand-over ended it");
                let contrary = match decision {
                    Decision::Accept => Decision::Abort,
                    Decision::Abort => Decision::Accept,
                };
                let asked = if decided_before {
                    leave_decided(&bucket, cell, decision).await.unwrap();
                    contrary
                } else {
                    decision
                };

                let (made, mut now) = resolve(&bucket, cell, id, asked).await.unwrap();
                assert_eq!(made, Some(decision));
                if (decision, asked) == (Decision::Accept, Decision::Abort) {
                    // Its target's to give effect to, which finds what it staged by it.
                    let reserved = now.transfer.as_ref().map(Transfer::group);
                    assert_eq!((reserved, now.epoch), (Some(id), old.epoch));
                    (_, now) = resolve(&bucket, cell, id, decision).await.unwrap();
                }
                let expected = match decision {
                    Decision::Accept => (old.epoch + 1, 101, 21),
                    Decision::Abort => (old.epoch, old.holder, old.token),
                };
                assert_eq!((now.epoch, now.holder, now.token), expected);
                assert!(now.transfer.is_none());
                // Its backup peer kept, till the destination uploads what it holds.
                assert_eq!(now.wal_peer, old.wal_peer);
                match decision {
                    Decision::Accept => {
                        assert!(matches!(source_counts().await, Err(Error::Fenced)));
                        let taken = check_takeable(cell, &now, old.token, None);
                        assert!(matches!(taken, Err(Error::Stale)));
                    }
                    Decision::Abort => source_counts().await.unwrap(),
                }
                // Asked again, either way, it changes nothing.
                let (made, again) = resolve(&bucket, cell, id, contrary).await.unwrap();
                assert_eq!((made, again.swaps), (None, now.swaps));
            }
        }
    }

    #[tokio::test]
    async fn an_ephemeral_cells_handover_moves_incarnation_or_aborts() {
        for decision in DECISIONS {
            for half_promoted in [false, true] {
                let bucket = bucket();
                let cell = layout::test_cell(9);
                crate::lifecycle::create_ephemeral(&bucket, cell, 7, Kind::Disk, 101, None)
                    .await
                    .unwrap();
                if half_promoted {
                    crate::testing::leave_half_promoted(&bucket, cell).await;
                }
                let source = held(&bucket, cell).await.unwrap();
                let id = [0xab; 16];
                let offer = Offer { cell, source, holder: 202, token: 0 };
                reserve(&bucket, id, &offer).await.unwrap();
                // Not deleted while handover is pending.
                assert!(matches!(
                    crate::lifecycle::delete_ephemeral(&bucket, cell, 101, 7).await,
                    Err(Error::Stale)
                ));
                let (made, now) = resolve(&bucket, cell, id, decision).await.unwrap();
                assert_eq!(made, Some(decision));
                assert!(now.transfer.is_none());
                let expected = match decision {
                    Decision::Accept => 202,
                    Decision::Abort => 101,
                };
                assert_eq!(now.ephemeral_owner, Some(expected));
            }
        }
    }

    /// A reservation of several cells, of a build before: read, and ended by no build after.
    #[tokio::test]
    async fn a_hand_over_of_several_cells_is_left_to_the_build_that_began_it() {
        let bucket = bucket();
        let cell = layout::test_cell(9);
        crate::lifecycle::create_ephemeral(&bucket, cell, 7, Kind::Disk, 101, None).await.unwrap();
        let source = held(&bucket, cell).await.unwrap();
        let (id, cells) = ([3; 16], vec![(cell.id, source.head.swaps), (cell.id + 1, 0)]);
        let transfer = Some(Transfer::new(id, cells, 202, 0));
        let reserved = Head { transfer, ..source.head.clone() };
        let reserved = swap(&bucket, cell, &source, reserved).await.unwrap();
        for decision in DECISIONS {
            let ended = resolve(&bucket, cell, id, decision).await;
            assert!(matches!(ended, Err(Error::Stale)));
        }
        assert_eq!(held(&bucket, cell).await.unwrap().head.swaps, reserved.head.swaps);
    }
}
