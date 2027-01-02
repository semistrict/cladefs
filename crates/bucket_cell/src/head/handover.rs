// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's hand-over from one host to another: one conditional write of its record
//! (`spec_models::handover`).
//!
//! The source has the cell change no more, and makes an [`Offer`]: which local directory the cell is
//! ([`Head::copy`]), and how many times its record was written ([`Head::swaps`]). The target copies
//! what the cell has there into a directory of its own, of a copy drawn at random, then writes the
//! record from the offer's to itself and that copy ([`move_cell`]). Nothing is reserved before, and
//! nothing is left to finish after.
//!
//! - **An offer is good for one move, of the record it was made of.** Any write of the record since
//!   ends it: the move itself, a deletion, a take, or the source's own
//!   ([`withdraw`]), which it makes before the cell changes again.
//! - **The record alone tells how it went.** A move changes the copy for good, whoever has the cell
//!   next, so a host finds that the cell left it by the record not naming its directory.
//! - **Several cells are several moves**, each its own, at the same time. Whoever moves them takes
//!   those moved back, or the others forward, if one fails (`spec_models::vm_move`).

use super::*;
use crate::lifecycle::incarnation_decommissioned;

/// A cell as its source offers it to a target. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    /// The source's local directory of it: a copy is one directory's, so it says whose it is too.
    pub copy: u64,
    /// The writes of its record before this offer: one more ends it.
    pub swaps: u64,
}

impl Offer {
    /// An offer of the cell of `head`: [`Error::Stale`] if no host has it in a directory of its own.
    pub fn of(head: &Head) -> Result<Self, Error> {
        match head.copy {
            Some(copy) if !head.deleted() => Ok(Self { copy, swaps: head.swaps }),
            _ => Err(Error::Stale),
        }
    }

    /// Whether `head` still has the cell where this offer found it.
    pub fn holds(&self, head: &Head) -> bool {
        !head.deleted() && head.copy == Some(self.copy)
    }

    /// Whether a move by this offer may still land on `head`: nothing wrote it since.
    pub fn is_live(&self, head: &Head) -> bool {
        self.holds(head) && head.swaps == self.swaps
    }
}

/// Whom a hand-over gives a cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    /// The incarnation of the target's host: whose an ephemeral cell is from then on, and which is no
    /// backup peer of a persistent one it was that of.
    pub host: u64,
    /// The holder of a persistent cell's writer's taking: 0 for an ephemeral one.
    pub holder: u64,
    /// The fencing token of the writer's placement: 0 for a cell of an incarnation's.
    pub token: u64,
    /// The local directory it staged the cell in, whole: a copy drawn for this attempt.
    pub copy: u64,
}

/// `head`, given to `target`.
fn moved(head: &Head, target: Target) -> Result<Head, Error> {
    let next = Head { copy: Some(target.copy), open_host: None, ..head.clone() };
    Ok(match head.ephemeral_owner {
        Some(_) => Head { ephemeral_owner: Some(target.host), ..next },
        // Its backup peer kept (`preserve_peer_on_take`), until the target uploads what it holds,
        // unless that is the target: its source uploaded all of it then.
        None => Head {
            wal_peer: head
                .wal_peer
                .clone()
                .filter(|peer| peer.incarnation != layout::WalId::Boot(target.host)),
            epoch: head
                .epoch
                .checked_add(1)
                .filter(|&epoch| epoch < Head::FINAL)
                .ok_or_else(|| Error::Corrupt("head epoch exhausted".into()))?,
            holder: target.holder,
            token: target.token,
            ..next
        },
    })
}

/// Moves `cell` to `target`, as `offer` offers it: one conditional write of its record, which
/// lands only on the record the offer was made of. Returns the head as the move left it, whether
/// this call landed it or one before did, its answer lost.
///
/// [`Error::Stale`] if the offer ended first: the cell was moved, taken, withdrawn or
/// deleted. [`Error::Decommissioned`] if the target's host was: its disk is taken for lost, so a
/// cell given to it would be too. The target's directory must be whole before; it is no cell's
/// until this lands.
pub async fn move_cell(
    bucket: &impl Bucket,
    cell: CellId,
    offer: &Offer,
    target: Target,
) -> Result<Held, Error> {
    let mut checked = false;
    loop {
        let found = read(bucket, cell).await?;
        let head = found.head()?.ok_or(Error::NoCell)?;
        if head.copy == Some(target.copy) && !head.deleted() {
            return found.into_held()?.ok_or(Error::NoCell);
        }
        if !offer.is_live(&head) {
            return Err(Error::Stale);
        }
        if head.ephemeral_owner.is_some() && !checked {
            if incarnation_decommissioned(bucket, target.host, cell, head.origin()).await? {
                return Err(Error::Decommissioned(target.host));
            }
            checked = true;
        }
        failpoint!("handover::move");
        match write(bucket, cell, &found, moved(&head, target)?).await {
            Ok(held) => return Ok(held),
            // Read again: this move's own, landed by a retry of it, or another's, which ends it.
            Err(Unwritten::Changed) => {}
            Err(unwritten) => return Err(swap_error(unwritten)),
        }
    }
}

/// What [`withdraw`] found.
#[derive(Clone, Debug)]
pub enum Withdrawn {
    /// The cell is the source's still, and no move by the offer lands from here on.
    Kept(Held),
    /// It has the cell no more: moved, taken by another, or deleted, as the head says; `None` once
    /// the collector removed that.
    Left(Option<Head>),
}

/// Ends `offer`, for `cell` to change again at its source: writes the record as it is, so that a move
/// still under way finds it written since. Writes nothing if something else ended the offer.
pub async fn withdraw(
    bucket: &impl Bucket,
    cell: CellId,
    offer: &Offer,
) -> Result<Withdrawn, Error> {
    loop {
        let found = read(bucket, cell).await?;
        let Some(head) = found.head()?.filter(|head| offer.holds(head)) else {
            return Ok(Withdrawn::Left(found.head()?));
        };
        if !offer.is_live(&head) {
            return Ok(Withdrawn::Kept(found.into_held()?.ok_or(Error::NoCell)?));
        }
        failpoint!("handover::withdraw");
        match write(bucket, cell, &found, head).await {
            Ok(held) => return Ok(Withdrawn::Kept(held)),
            Err(Unwritten::Changed) => {}
            Err(unwritten) => return Err(swap_error(unwritten)),
        }
    }
}
