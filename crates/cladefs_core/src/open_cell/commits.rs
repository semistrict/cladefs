// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Writing a cell and committing what was written: what a commit waits for, and what it makes of a
//! guest's commits that they be local, on the cell's backup peer, or uploaded.

use super::*;

/// The barriers a write is ordered with (doc-4's `WRITE` flags).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteBarriers<'a> {
    /// A barrier precedes the write (`WRITE_BARRIER`).
    pub before: bool,
    /// A commit follows it (`WRITE_COMMIT`), which seals the extent it writes too.
    pub after: Option<Commit>,
    /// The root that commit sets, if any (`WRITE_ROOT`), as a `COMMIT`'s with `COMMIT_ROOT` does:
    /// a sync's journal write, whose end the guest's filesystem records there (TASK-153.13).
    pub root: Option<&'a [u8]>,
}

/// What a commit asks to wait for (board 7409): a guest's commit, which a replicated cell upgrades
/// to its `replicated.fsync` / `Replicated` level (doc-21), or an ordering-only pre-barrier
/// (`WRITE_BARRIER`), which orders prior writes ahead of the write it precedes without waiting for
/// durability.
#[derive(Clone, Copy)]
enum CommitRequest {
    AdmittedDisk,
    Commit(Commit),
    Barrier,
}

impl CommitRequest {
    fn level(self) -> &'static str {
        match self {
            Self::Commit(commit) => commit.level(),
            Self::Barrier | Self::AdmittedDisk => Commit::Ordered.level(),
        }
    }
}

/// Where upload lag is enforced for an ordered image commit. Both paths wait for a
/// configured WAL. A guest disk admits work before taking the image lock so a stalled
/// uploader cannot block faults that need that lock (board 17452).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UploadLag {
    OnCommit,
    OnGuestAdmission,
}

/// When a commit completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Commit {
    /// Once ordered: the open cell makes it local soon after.
    Ordered,
    /// Once uploaded (`COMMIT_UPLOADED`): its segments acknowledged by the bucket, if the open
    /// cell has one; local, if not.
    Uploaded,
}

impl Commit {
    /// Its level's name, as doc-12 and the traces say it.
    pub fn level(self) -> &'static str {
        match self {
            Commit::Ordered => "ordered",
            Commit::Uploaded => "uploaded",
        }
    }
}

/// cladefs: the span of a commit's wait for object storage to hold the commits up to `epoch`, or
/// as many of them as its lag allows (`bucket_cell::trace`, TASK-258).
pub(super) fn upload_wait(epoch: u64) -> trace::Span {
    let span = trace::Span::start("commit.upload_wait");
    span.set_count(trace::COMMIT, epoch);
    span
}

impl LiveCell {
    /// Writes as [`write`](Self::write) does, ordered with `barriers` (`WRITE`'s flags): one
    /// request, where each is a round trip from the guest.
    pub async fn write_with_barriers(
        &self,
        extent: ExtentId,
        offset: u64,
        buffers: &[VolatileSlice<'_>],
        barriers: WriteBarriers<'_>,
    ) -> Result<()> {
        // A root is set by the commit after the write: there is none to set it.
        if barriers.root.is_some() && barriers.after.is_none() {
            return Err(Errno::EINVAL);
        }
        if barriers.before {
            self.commit_request(None, None, CommitRequest::Barrier).await?;
        }
        self.write(extent, offset, buffers).await?;
        match barriers.after {
            None => Ok(()),
            Some(commit) => self.commit_with(barriers.root, commit).await,
        }
    }

    /// Writes the bytes of `buffers`, in order, at `offset` in `extent`, which must be the open
    /// cell's cell's, and open (`WRITE`).
    pub async fn write(
        &self,
        extent: ExtentId,
        offset: u64,
        buffers: &[VolatileSlice<'_>],
    ) -> Result<()> {
        self.write_or_say_why(extent, offset, buffers).await.map_err(errno)
    }

    /// cladefs: [`write`](Self::write), whose error is its errno and says whether the cell itself is
    /// full ([`is_cell_full`]).
    pub async fn write_or_say_why(
        &self,
        extent: ExtentId,
        offset: u64,
        buffers: &[VolatileSlice<'_>],
    ) -> std::result::Result<(), anyhow::Error> {
        let admitted = self.admit(Changing::Contents)?;
        let len = buffers.iter().map(VolatileSlice::len).sum::<usize>();
        let _opening = self.opening.read(&self.halt).await?;
        // cladefs: from `buffers` to the open cell's file, a piece at a time, as the extent
        // daemon's memory holds no more of a request (TASK-149.17).
        let fill = |at: u64, piece: &mut [u8]| {
            gather(buffers, at as usize, piece);
        };
        let written =
            admitted.local().write_with(extent, offset, len as u64, OpenCell::PIECE, fill);
        written.await.map_err(write_error)
    }

    /// Commits what was written and freed, and `root` as the open cell's root if given, uploaded
    /// (`COMMIT` with `COMMIT_UPLOADED`). It seals the extents written before it; cladefs: no
    /// window maps any of them, and nothing in a window changes.
    pub async fn commit(&self, root: Option<&[u8]>) -> Result<()> {
        self.commit_with(root, Commit::Uploaded).await
    }

    /// cladefs: commits as [`LiveCell::commit`] does, but completing once ordered: a barrier,
    /// ordering what came before before what comes after (`COMMIT` without `COMMIT_UPLOADED`).
    /// [`LiveCell::flush`] makes the commits ordered so far local.
    pub async fn commit_ordered(&self, root: Option<&[u8]>) -> Result<()> {
        self.commit_with(root, Commit::Ordered).await
    }

    /// Finish an ordered image update whose caller already applied upload backpressure.
    pub async fn commit_admitted_disk(
        &self,
        root: Option<&[u8]>,
        capacity: Option<u64>,
    ) -> Result<()> {
        self.commit_request(root, capacity, CommitRequest::AdmittedDisk).await
    }

    /// cladefs: commits as [`LiveCell::commit_ordered`] does, completing once ordered and within
    /// its uploader's lag, but not waiting for the host's WAL that a `Fsync::Wal` cell's ordered
    /// commit waits for: for a caller that acknowledges nothing until [`LiveCell::durable`] says,
    /// allowing durability waits for different cells to overlap (board 16889).
    pub async fn commit_ordered_unwaited(&self, root: Option<&[u8]>) -> Result<()> {
        self.commit_request(root, None, CommitRequest::Barrier).await
    }

    /// cladefs: returns once the commits ordered so far are crash-durable: replicated to Peer WAL
    /// for a `Fsync::Wal` cell ([`LiveCell::waits_for_wal`]), else uploaded to the bucket
    /// ([`LiveCell::make_uploaded`], or flushed locally if the cell has no uploader). What
    /// [`LiveCell::commit_ordered_unwaited`] leaves to its caller.
    pub async fn durable(&self) -> Result<()> {
        if self.waits_for_wal() {
            self.make_wal_durable().await
        } else {
            self.make_uploaded().await
        }
    }

    /// Like [`LiveCell::commit_ordered`], atomically setting the cell's durable capacity to
    /// `capacity` in the same commit as `root` (board 15661, hotbed review 429 #2689).
    pub async fn commit_ordered_with_capacity(
        &self,
        root: Option<&[u8]>,
        capacity: u64,
    ) -> Result<()> {
        self.commit_request(root, Some(capacity), CommitRequest::Commit(Commit::Ordered)).await
    }

    /// cladefs: closes the open segment at a commit, as a commit waiting for its upload does, and
    /// returns once every segment closed is framed: for tests of what framing costs (TASK-330.2).
    #[cfg(test)]
    pub async fn frame_open_segment(&self) -> Result<()> {
        self.local.close_segment().map_err(errno)?;
        self.commit_ordered(None).await?;
        self.local.flush().await.map_err(errno)?;
        self.local.wait_framed().await.map_err(errno)
    }

    /// Makes the commits ordered so far durable on the host's local disk (`cell_dir`).
    pub async fn flush(&self) -> Result<()> {
        self.local.flush().await.map_err(errno)
    }

    /// cladefs: makes the commits ordered so far local, and does nothing more
    /// ([`LocalCell::flush_commits`](local_cell::LocalCell::flush_commits)): failing, it leaves the
    /// cell as good as it was, unless the disk's error is none that passes.
    pub async fn flush_commits(&self) -> Result<()> {
        self.local.flush_commits().await.map_err(|refused| errno(refused.into_cause()))
    }

    /// Makes the commits ordered so far durable on the Peer WAL and guarantees
    /// `<C>head.wal == Some(wal_id)` via CAS before returning (board 16717, board 17272), then
    /// respects local cell-disk pressure via [`Self::within_lag`].
    pub(super) async fn make_wal_durable(&self) -> Result<()> {
        self.sync_ordered_wal().await?;
        self.within_lag().await
    }

    pub(super) async fn sync_ordered_wal(&self) -> Result<()> {
        let epoch = self.local.last_commit().map_err(errno)?;
        if let Some(uploader) = self.uploader.as_ref() {
            upload_wait(epoch)
                .run_async(uploader.make_wal_durable(epoch))
                .await
                .map_err(upload_errno)?;
        }
        Ok(())
    }

    /// cladefs: makes the commits ordered so far Wal, for a cell whose guests' `fsync`s are
    /// ([`LiveCell::waits_for_wal`]): on its backup peer, or in the bucket, so that losing this host
    /// loses none; Local, for any other. What answers a request that commits and isn't a guest's
    /// `COMMIT`, a resize or a version, waits for: before, those of a `Wal` cell were answered
    /// Local, and went with the host.
    pub async fn make_wal_or_local(&self) -> Result<()> {
        match self.waits_for_wal() {
            true => self.sync_ordered_wal().await,
            false => self.flush().await,
        }
    }

    /// Returns whether guest `fsync` commits on this open cell wait for the distributed Peer WAL
    /// (`Fsync::Wal`) rather than completing asynchronously as `Ordered`.
    pub fn waits_for_wal(&self) -> bool {
        self.uploader.as_ref().is_some_and(|uploader| uploader.waits_for_wal())
    }

    /// The bucket taking behind this live connection, once it has a writer.
    pub fn writer_epoch(&self) -> Option<u64> {
        self.uploader.as_ref()?.writer_epoch()
    }

    /// Returns the backup peer currently attached to this cell's bucket head, if any.
    pub fn wal_peer(&self) -> Option<bucket_cell::layout::WalPeer> {
        self.uploader.as_ref().and_then(|uploader| uploader.wal_peer())
    }

    /// Makes the commits ordered so far uploaded, if the open cell has an uploader; local, if not.
    pub(super) async fn make_uploaded(&self) -> Result<()> {
        let epoch = self.make_local().await?;
        match self.uploader.as_ref() {
            Some(uploader) => {
                let uploaded = uploader.uploaded(epoch);
                upload_wait(epoch).run_async(uploaded).await.map_err(upload_errno)
            }
            None => Ok(()),
        }
    }

    /// cladefs: makes every commit ordered so far local, and returns the commit number of the
    /// latest: what [`LiveCell::uploaded`] waits for. It blocks on the open cell's I/O.
    pub async fn make_local(&self) -> Result<u64> {
        let epoch = self.local.last_commit().map_err(errno)?;
        self.flush().await?;
        Ok(epoch)
    }

    /// cladefs: returns once the commits up to `epoch` ([`LiveCell::make_local`]) are in
    /// object storage, as [`LiveCell::wait_uploaded`] does: a future, which holds no thread
    /// while it waits (TASK-43.6). `ENOTSUP` without an uploader.
    pub fn uploaded(
        &self,
        epoch: u64,
    ) -> impl std::future::Future<Output = Result<()>> + Send + use<> {
        let waiting = self.uploader.as_ref().map(|uploader| uploader.uploaded(epoch));
        async move {
            match waiting {
                Some(waiting) => waiting.await.map_err(upload_errno),
                None => Err(Errno::ENOTSUP),
            }
        }
    }

    /// Whether the cell's bucket holds all it committed: never of an ephemeral one, which has none.
    pub fn is_uploaded(&self) -> Result<bool> {
        let committed = self.committed()?;
        Ok(self.uploader.as_ref().is_some_and(|uploader| uploader.has_uploaded(committed)))
    }

    /// Synchronously clears `<C>head.wal_peer = None` and drops the backup peer once cold object
    /// storage has acknowledged every WAL-durable commit (used by `SyncCell`).
    pub fn detach_wal_if_caught_up(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + use<> {
        let detaching = self.uploader.as_ref().map(|uploader| uploader.detach_wal_if_caught_up());
        async move {
            match detaching {
                Some(detaching) => detaching.await.map_err(upload_errno),
                None => Ok(()),
            }
        }
    }

    /// cladefs: what the open cell's uploader has done, and has left to do, if it has one
    /// (TASK-50.5).
    pub fn upload_status(&self) -> Result<Option<local_cell::upload::UploadStatus>> {
        let uploading = self.uploader.as_ref().filter(|uploader| !uploader.is_at_version());
        uploading.map(|uploader| uploader.status().map_err(upload_errno)).transpose()
    }

    /// cladefs: waits until every commit ordered so far is uploaded, as before
    /// a clean stop (TASK-39.7). `ENOTSUP` without an uploader.
    pub async fn wait_uploaded(&self) -> Result<()> {
        if self.uploader.as_ref().is_none() {
            return Err(Errno::ENOTSUP);
        }
        self.make_uploaded().await
    }

    /// Returns a `'static` future resolving once all currently committed epochs are acknowledged in
    /// the bucket, without retaining a strong reference to `OpenCell` (so the `OpenCell` can be
    /// parked in `Kept` and adopted in-place by a foreground writer while a background drainer
    /// waits for cold upload completion; board 17273).
    pub fn wait_uploaded_future(&self) -> Result<futures::future::BoxFuture<'static, Result<()>>> {
        let uploader = self.uploader.as_ref().ok_or(Errno::ENOTSUP)?;
        let epoch = self.local.last_commit().map_err(errno)?;
        let uploaded = uploader.uploaded(epoch);
        Ok(Box::pin(
            async move { upload_wait(epoch).run_async(uploaded).await.map_err(upload_errno) },
        ))
    }

    /// Writes `slices` at offset 0 of `extent` and immediately commits `root` (and optional
    /// `capacity`) at `Commit::Ordered` durability (Peer WAL when `waits_for_wal()`).
    ///
    /// Holding `LocalCell`'s commit lock and write gate across both steps guarantees `slices` are
    /// the exact plaintext of `extent`, allowing the WAL encoder to copy them directly without
    /// reading and AES-XTS decrypting `extent` back from `LocalCell`.
    ///
    /// Its error is its errno, and says whether the cell itself is full ([`is_cell_full`]).
    pub async fn write_and_commit_ordered(
        &self,
        extent: ExtentId,
        slices: &[&[u8]],
        root: Option<&[u8]>,
        capacity: Option<u64>,
    ) -> std::result::Result<(), (local_cell::WriteCommitPhase, anyhow::Error)> {
        self.write_and_commit_ordered_with_cb(
            extent,
            slices,
            root,
            capacity,
            None,
            UploadLag::OnCommit,
        )
        .await
    }

    pub async fn write_and_commit_ordered_with_cb(
        &self,
        extent: ExtentId,
        slices: &[&[u8]],
        root: Option<&[u8]>,
        capacity: Option<u64>,
        on_durable: Option<&mut (dyn FnMut() + Send)>,
        lag: UploadLag,
    ) -> std::result::Result<(), (local_cell::WriteCommitPhase, anyhow::Error)> {
        let span = trace::Span::start("store.commit");
        span.set_cell(self.cell());
        let level = if self.waits_for_wal() { "wal" } else { "ordered" };
        span.set(trace::LEVEL, level);
        let mut phase = local_cell::WriteCommitPhase::Write;
        let res = span
            .run_async(async {
                let admitted = self.admit(Changing::Contents)?;
                if capacity.is_some() {
                    phase = local_cell::WriteCommitPhase::Commit;
                    drop(self.admit(Changing::Capacity)?);
                    phase = local_cell::WriteCommitPhase::Write;
                }
                let started = std::time::Instant::now();
                // Hold `opening.read` ONLY across the local write+commit, releasing it before
                // waiting for WAL sync, head attach, or upload lag (review 1019 #5627). Defer any
                // raw-segment write-behind until after `on_durable` wakes the guest.
                let (res, behind) = {
                    let _opening = self.opening.read(&self.halt).await?;
                    let committing = std::time::Instant::now();
                    let out = admitted
                        .local()
                        .write_and_commit_ordered_deferred(extent, slices, root, capacity)
                        .await
                        .map_err(|(err_phase, err)| {
                            phase = err_phase;
                            write_error(err)
                        })?;
                    stats::add_since(Counter::CommitStoreNs, committing);
                    out
                };
                phase = local_cell::WriteCommitPhase::Commit;
                let waiting = std::time::Instant::now();
                let waited = async {
                    if let Some(uploader) = self.uploader.as_ref()
                        && uploader.waits_for_wal()
                    {
                        upload_wait(res.epoch)
                            .run_async(uploader.make_wal_durable(res.epoch))
                            .await
                            .map_err(upload_errno)?;
                    }
                    if lag == UploadLag::OnCommit {
                        self.within_lag().await
                    } else {
                        self.uploading()
                    }
                }
                .await;
                stats::add_since(Counter::CommitWaitNs, waiting);
                stats::count_since(Counter::Commits, Counter::CommitNs, started);
                if waited.is_ok()
                    && let Some(cb) = on_durable
                {
                    cb();
                }
                if let Some(behind) = behind {
                    behind.run().await;
                }
                waited.map_err(anyhow::Error::from)
            })
            .await;
        res.map_err(|e| (phase, e))
    }

    /// Whether commits ordered are not yet durable on local disk: waiting for
    /// [`LiveCell::flush`], or taken by a flush in flight, which it waits for.
    pub fn flush_pending(&self) -> bool {
        self.local.flush_pending()
    }

    /// Whether periodic background local flushing (`flush_behind`) still has work for this cell.
    pub fn background_flush_pending(&self, _grace: std::time::Duration) -> bool {
        self.local.flush_pending()
    }

    /// cladefs: a listener told once a commit is ordered after it was made
    /// ([`LocalCell::listen_ordered`](local_cell::LocalCell::listen_ordered)): what its daemon's
    /// flusher sleeps on while nothing is pending.
    pub fn listen_ordered(&self) -> event_listener::EventListener {
        self.local.listen_ordered()
    }

    /// cladefs: counts a turn its daemon took at making its commits local, whether or not it
    /// flushed: a commit made before a turn began is local once the turn ends (TASK-110).
    pub fn flush_turned(&self) {
        self.flush_turns.fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// cladefs: the turns its daemon has taken at making its commits local ([`flush_turned`]).
    ///
    /// [`flush_turned`]: LiveCell::flush_turned
    pub fn flush_turns(&self) -> u64 {
        self.flush_turns.load(std::sync::atomic::Ordering::Acquire)
    }

    /// cladefs: in a span of its own, `store.commit` (`bucket_cell::trace`, TASK-258), whose
    /// children are its phases: `commit.seal` and `commit.write`, the open cell's; then, local or
    /// uploaded, `store.flush`, and `commit.upload_wait` as it waits for object storage.
    pub(super) async fn commit_with(&self, root: Option<&[u8]>, commit: Commit) -> Result<()> {
        self.commit_request(root, None, CommitRequest::Commit(commit)).await
    }

    /// Commits for `request`, tracing and counting the commit (board 7409).
    async fn commit_request(
        &self,
        root: Option<&[u8]>,
        capacity: Option<u64>,
        request: CommitRequest,
    ) -> Result<()> {
        let span = trace::Span::start("store.commit");
        span.set_cell(self.cell());
        let level = match request {
            CommitRequest::Commit(Commit::Ordered) | CommitRequest::AdmittedDisk
                if self.waits_for_wal() =>
            {
                "wal"
            }
            other => other.level(),
        };
        span.set(trace::LEVEL, level);
        span.run_async(async {
            let admitted = self.admit(Changing::Contents)?;
            if capacity.is_some() {
                drop(self.admit(Changing::Capacity)?);
            }
            let started = std::time::Instant::now();
            let committed = self.commit_and_wait(&admitted, root, capacity, request).await;
            stats::count_since(Counter::Commits, Counter::CommitNs, started);
            committed
        })
        .await
    }

    /// Commits, and waits as `request` says: for the uploader's lag, the host's disk, or object
    /// storage; the commit's phases, each counted ([`stats::Stats::commits`]).
    async fn commit_and_wait(
        &self,
        admitted: &Admitted<'_>,
        root: Option<&[u8]>,
        capacity: Option<u64>,
        request: CommitRequest,
    ) -> Result<()> {
        let committing = std::time::Instant::now();
        match capacity {
            Some(cap) => {
                admitted.local().commit_ordered_with_capacity(root, cap).await.map_err(errno)?
            }
            None => admitted.local().commit_ordered(root).await.map_err(errno)?,
        }
        stats::add_since(Counter::CommitStoreNs, committing);
        let waiting = std::time::Instant::now();
        let waited = match request {
            CommitRequest::AdmittedDisk => {
                if self.waits_for_wal() {
                    self.sync_ordered_wal().await?;
                }
                self.uploading()
            }
            CommitRequest::Barrier => self.within_lag().await,
            CommitRequest::Commit(Commit::Uploaded) => self.make_uploaded().await,
            CommitRequest::Commit(Commit::Ordered) if self.waits_for_wal() => {
                self.make_wal_durable().await
            }
            CommitRequest::Commit(Commit::Ordered) => self.within_lag().await,
        };
        stats::add_since(Counter::CommitWaitNs, waiting);
        waited
    }

    /// Non-blocking check for whether this cell is currently within its lag bound, its share of a
    /// disk under pressure (board 17452). Returns `Ok(true)` immediately when no
    /// uploader is attached or no backpressure wait is needed, `Ok(false)` when a caller should
    /// await [`Self::within_lag`], and `Err` on a terminal uploader or local-cell failure.
    pub fn is_within_lag(&self) -> Result<bool> {
        let Some(uploader) = self.uploader.as_ref() else { return Ok(true) };
        // Its cell's failure first, whatever its uploader says, as [`Self::within_lag`] does.
        self.local.last_commit().map_err(errno)?;
        uploader.is_within_lag().map_err(upload_errno)
    }

    /// Whether local disk headroom for an incoming write of `incoming_bytes` plus `margin` is
    /// tight (host disk under pressure or close to an allotment, pressure-share, or disk cap).
    pub fn disk_headroom_tight(&self, incoming_bytes: u64, margin: u64) -> bool {
        self.disk_footprint().upgrade().is_some_and(|fp| fp.headroom_tight(incoming_bytes, margin))
    }

    /// cladefs: returns once the open cell is within its lag bound: at once, unless it is past its
    /// share of a disk under pressure with segments not uploaded, whatever its `Fsync` (doc-7, The
    /// lag bound), so that the host's disk holds no more. Fails at once if its uploader did for
    /// good (TASK-550, TASK-582).
    pub async fn within_lag(&self) -> Result<()> {
        let Some(uploader) = self.uploader.as_ref() else { return Ok(()) };
        let epoch = self.local.last_commit().map_err(errno)?;
        upload_wait(epoch).run_async(uploader.lag()).await.map_err(upload_errno)
    }

    /// cladefs: commits what the open cell's block image freed after its last commit, if it did: a
    /// `BlockDevice` frees what its new root no longer names once that root is committed, and leaves
    /// the frees to its next commit. To call once the image is flushed and nothing writes it, before
    /// what asks the cell to be at rest: a version, a checkpoint.
    pub async fn commit_image_frees(&self) -> Result<()> {
        if self.is_quiescent()? {
            return Ok(());
        }
        self.commit_ordered(None).await
    }
}
