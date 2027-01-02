// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell in memory offered to another host ([`LiveCell::offer`]): it stays as it is until the target
//! has it, or the offer is withdrawn and it goes on.

use super::*;
use crate::halt::CellGuard;
use local_cell::Index;
use tokio::sync::RwLockWriteGuard;

/// What the target of a hand-over is to have of a cell in memory, beside its files.
#[derive(Clone, Debug)]
pub struct OfferedCell {
    /// What of the cell its host's disk has, in those files.
    pub index: Index,
    /// Of a persistent cell, its head, which it moves from, and which nothing here writes meanwhile.
    pub head: Option<Arc<bucket_cell::layout::Head>>,
}

/// An offer of a cell that nobody was told of yet ([`LiveCell::offer`]). Dropped, it is none: the cell
/// goes on as if it had never been asked for, its bucket not asked.
#[must_use]
pub struct UntoldOffer<'a> {
    live: &'a LiveCell,
    cell: OfferedCell,
    asked: Asked<'a>,
    // Whatever changes the cell holds one of these.
    _changing: [CellGuard<'a, RwLockWriteGuard<'a, ()>>; 2],
}

/// The uploader asked for an offer, if the cell has one: it hears that it is none as this drops.
struct Asked<'a>(Option<&'a local_cell::upload::Uploader<HostDir>>);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if let Some(uploader) = self.0 {
            uploader.end_offer();
        }
    }
}

impl UntoldOffer<'_> {
    /// What the target is to have.
    pub fn cell(&self) -> &OfferedCell {
        &self.cell
    }

    /// Makes the offer: it stands until it is withdrawn ([`LiveCell::withdraw`]), and whoever would
    /// change the cell meanwhile is refused (`EBUSY`).
    pub fn stand(mut self) -> OfferedCell {
        self.live.offered.send_replace(true);
        self.asked.0 = None;
        self.cell
    }
}

impl LiveCell {
    /// Has the files of the cell hold all that is committed so far, for a hand-over to copy them ahead
    /// of its offer: nothing else of the cell changes, and its writes wait for no disk.
    pub async fn close_segment(&self) -> Result<(), Error> {
        self.local.close_now().await.map(drop).map_err(Error::new)
    }

    /// Offers the cell to another host, as of its last commit: nothing changes it from now on, nor its
    /// head. `EBUSY` if an offer of it stands. Dropped before it returns, it offers nothing.
    pub async fn offer(&self) -> Result<UntoldOffer<'_>, Error> {
        let admitted = self.admit(Changing::Cell)?;
        let changing =
            [self.versions_ops.write(&self.halt).await?, self.opening.write(&self.halt).await?];
        // From here on, as what follows may fail with the uploader asked.
        let asked = Asked(self.uploader.as_ref());
        let head = match asked.0 {
            Some(uploader) => Some(uploader.offer().await.map_err(crate::bucket::failed)?),
            None => None,
        };
        let index = admitted.local().index().await.map_err(Error::new)?;
        Ok(UntoldOffer {
            live: self,
            cell: OfferedCell { index, head },
            asked,
            _changing: changing,
        })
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
