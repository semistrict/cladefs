// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell offered to another host ([`Uploader::offer`]), its uploader paused
//! (`spec_models::handover`).
//!
//! An offer is good for a move of the cell from its head as it is, and any write of the head ends it. So
//! while one stands the uploader writes nothing of the head, and lets no file of the cell's go: the
//! target brings them. Segments already on their way to the bucket go on, as they name nothing: the
//! cell's next writer, here or there, finds them or sends its own.
//!
//! [`Uploader::withdraw`] ends the offer by writing the head as it is, and the uploader goes on from
//! where it was. It fails if the cell moved first: nothing of the cell is this host's any more.

use super::*;

/// The offer of a cell, as its uploader and who asked for it tell each other.
#[derive(Default)]
pub(super) enum Offering {
    #[default]
    None,
    /// Asked for: what is under way with the head is settled first.
    Wanted,
    /// It stands, as the cell's head is.
    Standing(Arc<Head>),
    /// It is to end, or not to begin.
    Withdrawing,
}

impl<D: Dir> Uploader<D> {
    /// Offers the cell to another host: returns its head, which moves by the offer go from, and which
    /// nothing here writes until the offer is withdrawn ([`Uploader::withdraw`]). Asked again, it
    /// returns the same. Dropped before it returns, it offers nothing.
    pub async fn offer(&self) -> Result<Arc<Head>, Failure> {
        struct Asked<'a, D: Dir>(Option<&'a Shared<D>>);
        impl<D: Dir> Drop for Asked<'_, D> {
            fn drop(&mut self) {
                if let Some(shared) = self.0 {
                    shared.end_offer(&mut shared.progress());
                }
            }
        }
        let shared = &*self.shared;
        shared.writer_or_failed()?.ok_or_else(|| Failure::msg("no writer: nothing to offer"))?;
        let mut asked = Asked(Some(shared));
        loop {
            let changed = shared.changed.listen();
            {
                let mut progress = shared.progress();
                if let Some(failed) = &progress.failed {
                    return Err(failed.clone());
                }
                match &progress.offering {
                    Offering::Standing(head) => {
                        asked.0 = None;
                        return Ok(Arc::clone(head));
                    }
                    Offering::None => {
                        progress.offering = Offering::Wanted;
                        shared.wake.notify_one();
                    }
                    Offering::Wanted | Offering::Withdrawing => {}
                }
            }
            changed.await;
        }
    }

    /// Ends the cell's offer, if one stands: no move by it lands any more once this returns. Fails if
    /// one did, or if another writer took the cell, or deleted it, and the uploader with it.
    pub async fn withdraw(&self) -> Result<(), Failure> {
        let shared = &*self.shared;
        loop {
            let changed = shared.changed.listen();
            {
                let mut progress = shared.progress();
                if let Some(failed) = &progress.failed {
                    return Err(failed.clone());
                }
                if matches!(progress.offering, Offering::None) {
                    return Ok(());
                }
                shared.end_offer(&mut progress);
            }
            changed.await;
        }
    }

    /// Has the cell's offer end, if one stands or is being made, which nobody was told of: returns at
    /// once, before it has.
    pub fn end_offer(&self) {
        self.shared.end_offer(&mut self.shared.progress());
    }
}

/// What has an offer's uploader look up.
enum Roused {
    /// Something under way happened.
    Happened(Happened),
    /// It was woken: to stop, or as the offer is to end.
    Woken,
}

impl<D: Dir, B: bucket_cell::Bucket> Shared<D, B> {
    /// Has the offer in `progress` end, or not begin.
    fn end_offer(&self, progress: &mut Progress) {
        if matches!(progress.offering, Offering::Wanted | Offering::Standing(_)) {
            progress.offering = Offering::Withdrawing;
            self.wake.notify_one();
        }
    }

    /// Whether an offer is asked for. One given up on before it began ends here.
    pub(super) fn offer_wanted(&self) -> bool {
        let mut progress = self.progress();
        match progress.offering {
            Offering::Wanted => true,
            Offering::Withdrawing => {
                self.no_offer(&mut progress);
                false
            }
            Offering::None | Offering::Standing(_) => false,
        }
    }

    fn no_offer(&self, progress: &mut Progress) {
        progress.offering = Offering::None;
        self.changed.notify(usize::MAX);
    }

    /// Offers the cell, and returns once the offer ended: withdrawn, so that the uploader goes on; or
    /// with the cell, as the uploader is to stop at once. Fails as the uploader does then.
    pub(super) async fn offering(
        &self,
        writer: &Arc<Writer<B>>,
        state: &mut UploadLoop,
    ) -> Result<(), Failure> {
        // What writes the head first: an offer of a head yet to be written would end at once.
        self.abort_round();
        while state.relocating.is_some()
            || state.slots.ack_work.is_some()
            || state.slots.state_work.is_some()
            || state.slots.open_host_work.is_some()
        {
            let happened = self.poll_next_event(state, false).await;
            self.handle_event(writer, state, happened, false).await?;
            if self.stops_at_once() {
                return Ok(());
            }
        }
        // A checkpoint under way may hold the head for its last write, and goes on beside.
        let offered = {
            let mut offering = writer.offer().boxed();
            loop {
                let happened = {
                    let under_way = under_way((&mut state.slots, &mut state.in_flight));
                    match futures::future::select(&mut offering, under_way).await {
                        futures::future::Either::Left((offered, _)) => break offered?,
                        futures::future::Either::Right((happened, _)) => happened,
                    }
                };
                self.handle_event(writer, state, happened, false).await?;
            }
        };
        fail::fail_point!("upload::offering");
        {
            let mut progress = self.progress();
            // Given up on meanwhile, it was told to no one.
            if !matches!(progress.offering, Offering::Wanted) {
                self.no_offer(&mut progress);
                return Ok(());
            }
            progress.offering = Offering::Standing(Arc::new(offered.head().clone()));
            self.changed.notify(usize::MAX);
        }
        bucket_cell::buggify::probe("upload_offered");
        // An upload that fails meanwhile ends the uploader, once the cell is known to be its still:
        // the target needs nothing of what the bucket refused.
        let mut failed = None;
        while self.stands() {
            if self.stops_at_once() {
                return Ok(());
            }
            let roused = {
                let under_way = under_way((&mut state.slots, &mut state.in_flight));
                let woken = std::pin::pin!(self.wake.notified());
                match futures::future::select(woken, under_way).await {
                    futures::future::Either::Left(((), _)) => Roused::Woken,
                    futures::future::Either::Right((happened, _)) => Roused::Happened(happened),
                }
            };
            if let Roused::Happened(happened) = roused
                && let Err(err) = self.handle_event(writer, state, happened, false).await
            {
                failed.get_or_insert(err);
            }
        }
        offered.withdraw().await?;
        self.no_offer(&mut self.progress());
        failed.map_or(Ok(()), Err)
    }

    /// Whether the offer goes on standing: a stop ends it too, as what the cell lacks in the bucket is
    /// uploaded before.
    fn stands(&self) -> bool {
        let progress = self.progress();
        progress.cut || (!progress.stop && matches!(progress.offering, Offering::Standing(_)))
    }

    /// Whether the uploader is to stop uploading nothing more.
    fn stops_at_once(&self) -> bool {
        let progress = self.progress();
        progress.failed.is_some() || (progress.stop && progress.cut)
    }
}

/// What happens next of the work under way beside the uploader's loop.
fn under_way<'a>(
    (slots, in_flight): (&'a mut Slots, &'a mut InFlight),
) -> impl Future<Output = Happened> + Unpin + 'a {
    futures::future::poll_fn(move |cx| slots.poll(cx, in_flight))
}
