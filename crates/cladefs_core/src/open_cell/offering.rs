// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell in memory offered to another host ([`LiveCell::offer`]): it stays as it is until the target
//! has it, or the offer is withdrawn and it goes on.

use super::*;
use crate::halt::CellGuard;
use local_cell::CellIndex;
use tokio::sync::RwLockWriteGuard;

/// What the target of a hand-over is to have of a cell in memory, beside its files.
#[derive(Clone, Debug)]
pub struct OfferedCell {
    /// What the cell holds that its bucket lacks: none for an ephemeral cell, whose files say it.
    pub index: Option<CellIndex>,
    /// Of a persistent cell, its head, which it moves from, and which nothing here writes meanwhile.
    pub head: Option<Arc<bucket_cell::layout::Head>>,
}

/// An offer of a cell that nobody was told of yet ([`LiveCell::offer`]). Dropped, it is none: the cell
/// goes on as if it had never been asked for, its bucket not asked.
#[must_use]
pub struct UntoldOffer<'a> {
    live: &'a LiveCell,
    cell: Option<OfferedCell>,
    // Whatever changes the cell holds one of these.
    _changing: [CellGuard<'a, RwLockWriteGuard<'a, ()>>; 2],
}

impl UntoldOffer<'_> {
    /// What the target is to have.
    pub fn cell(&self) -> &OfferedCell {
        self.cell.as_ref().expect("an offer not made yet")
    }

    /// Makes the offer: it stands until it is withdrawn ([`LiveCell::withdraw`]), and whoever would
    /// change the cell meanwhile is refused (`EBUSY`).
    pub fn stand(mut self) -> OfferedCell {
        self.live.offered.send_replace(true);
        self.cell.take().expect("an offer not made yet")
    }
}

impl Drop for UntoldOffer<'_> {
    fn drop(&mut self) {
        if self.cell.is_some()
            && let Some(uploader) = &self.live.uploader
        {
            uploader.end_offer();
        }
    }
}

impl LiveCell {
    /// Offers the cell to another host, as of its last commit: nothing changes it from now on, nor its
    /// head. `EBUSY` if an offer of it stands. Dropped before it returns, it offers nothing.
    pub async fn offer(&self) -> Result<UntoldOffer<'_>, Error> {
        let admitted = self.admit(Changing::Cell)?;
        let changing =
            [self.versions_ops.write(&self.halt).await?, self.opening.write(&self.halt).await?];
        // From here on, as what follows may fail with the uploader asked.
        let mut offer = UntoldOffer {
            live: self,
            cell: Some(OfferedCell { index: None, head: None }),
            _changing: changing,
        };
        let head = match admitted.uploader() {
            Some(uploader) => Some(uploader.offer().await.map_err(crate::bucket::failed)?),
            None => None,
        };
        let index = admitted.local().index().await.map_err(Error::new)?;
        offer.cell = Some(OfferedCell { index, head });
        Ok(offer)
    }

    /// Withdraws the cell's offer, if one stands, so that no move by it lands any more, and the cell
    /// goes on as it is. Of an ephemeral cell, its caller has the bucket end the offer first. Fails,
    /// and the cell with it, if a persistent one moved by the offer first, or its bucket refuses to say.
    pub async fn withdraw(&self) -> Result<(), Error> {
        if let Some(uploader) = &self.uploader {
            uploader.withdraw().await.map_err(crate::bucket::failed)?;
        }
        self.offered.send_replace(false);
        Ok(())
    }

    /// Whether it is offered to another host.
    pub fn is_offered(&self) -> bool {
        *self.offered.borrow()
    }

    /// Returns once an offer of the cell stands: at once if one does; never, once the cell is gone,
    /// which this doesn't keep.
    pub fn until_offered(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut offered = self.offered.subscribe();
        async move {
            if offered.wait_for(|offered| *offered).await.is_err() {
                std::future::pending().await
            }
        }
    }
}
