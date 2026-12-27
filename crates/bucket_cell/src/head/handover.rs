// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's hand-over from one host to another: one conditional write of its record
//! (`spec_models::handover`).
//!
//! The source closes the cell and makes an [`Offer`]: which local directory the cell is
//! ([`Head::copy`]), and how many times its record was written ([`Head::swaps`]). The target copies
//! the directory into one of its own, of a copy drawn at random, then writes the record from the
//! offer's to itself and that copy ([`move_cell`]). Nothing is reserved before, and nothing is left
//! to finish after.
//!
//! - **An offer is good for one move, of the record it was made of.** Any write of the record since
//!   ends it: the move itself, a deletion, a promotion, a take, or the source's own
//!   ([`withdraw`]), which it makes before it opens the cell again.
//! - **The record alone tells how it went.** A move changes the copy for good, whoever has the cell
//!   next, so a host finds that the cell left it by the record not naming its directory.
//! - **Several cells are several moves**, each its own. Whoever moves them stages every one before
//!   it moves the first, and takes those moved back, or the others forward, if one fails
//!   (`spec_models::vm_move`).

use super::*;
use crate::lifecycle::incarnation_decommissioned;

/// A cell as its source offers it to a target. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    /// The source's local directory of it: a copy is one directory's, so it says whose it is too.
    pub copy: u64,
    /// The writes of its record before this offer: one more ends it.
    pub swaps: u64,
    /// The epoch of its last writer before this offer: a backup peer attached since is of a later one.
    pub epoch: u64,
    /// The last commit of its log, if its source knows that the directory and the bucket hold every
    /// commit of the cell's answered for: its backup peer ([`Head::wal_peer`]) has nothing that they
    /// lack. None says that the peer may.
    pub whole_through: Option<u64>,
}

impl Offer {
    /// An offer of the cell of `head`, which says nothing of its log: [`Error::Stale`] if no host has
    /// it in a directory of its own.
    pub fn of(head: &Head) -> Result<Self, Error> {
        match head.copy {
            Some(copy) if !head.deleted() => {
                Ok(Self { copy, swaps: head.swaps, epoch: head.epoch, whole_through: None })
            }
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

    /// What this offer's source said of the log ([`Self::whole_through`]), if it holds by `head`, the
    /// cell's since a move by this offer: no writer since answers for commits by a backup peer of its
    /// own, whether or not one took the cell (`spec_models::peer_wal`'s rule `said_while_same_peer`).
    /// None too of a head that names no peer: there is none to do without.
    pub fn whole_since(&self, head: &Head) -> Option<u64> {
        let same_peer = head.wal_peer.as_ref().is_some_and(|peer| peer.epoch <= self.epoch);
        self.whole_through.filter(|_| same_peer)
    }
}

/// Whom a hand-over gives a cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    /// The incarnation of the target's host, for an ephemeral cell or one being promoted; the
    /// holder of its writer's taking, for a persistent one.
    pub holder: u64,
    /// The fencing token of the writer's placement: 0 for a cell of an incarnation's.
    pub token: u64,
    /// The local directory it staged the cell in, whole and synced: a copy drawn for this attempt.
    pub copy: u64,
}

/// `head`, given to `target`.
fn moved(head: &Head, target: Target) -> Result<Head, Error> {
    let next = Head { copy: Some(target.copy), ..head.clone() };
    Ok(match (head.ephemeral_owner, head.promoting) {
        (Some(_), _) => Head { ephemeral_owner: Some(target.holder), ..next },
        (None, Some(_)) => Head { promoting: Some(target.holder), token: 0, ..next },
        // Its backup peer kept (`preserve_peer_on_take`), until the target uploads what it holds.
        (None, None) => Head {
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
/// [`Error::Stale`] if the offer ended first: the cell was moved, taken, withdrawn, promoted or
/// deleted. [`Error::Decommissioned`] if the target's host was: its disk is taken for lost, so a
/// cell given to it would be too. The target's directory must be synced before; it is no cell's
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
        if head.ephemeral_owner.or(head.promoting).is_some() && !checked {
            if incarnation_decommissioned(bucket, target.holder, cell, head.origin()).await? {
                return Err(Error::Decommissioned(target.holder));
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

/// Ends `offer`, for its source to open `cell` again: writes the record as it is, so that a move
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
