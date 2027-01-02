// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell in this process's memory ([`LiveCell`]): what it holds, its uploader, and its standing.
//!
//! There is one of a cell on a host, however many use it. Its VM, or the daemon working on it for a
//! while, reads and maps it through an [`OpenCell`](super::OpenCell) of its own, which comes and goes;
//! the cell stays as it is meanwhile, and goes on uploading, until what keeps it closes it
//! ([`LiveCell::close`]).

use super::*;
use crate::faults::failpoint;
use tokio::sync::OnceCell;

/// A cell in this process's memory. See the module docs.
pub struct LiveCell {
    /// The host context the cell is open on (board 10962).
    pub host: Arc<crate::Host>,
    pub(super) local: Arc<LocalCell<HostDir>>,
    /// The bucket the cell's description names, which it is kept in (`host_cell::Opened`,
    /// TASK-165.6).
    pub(super) bucket: Arc<bucket_cell::object_bucket::ObjectBucket>,
    /// Its directory, which keeps what it was forked from.
    pub(super) path: std::path::PathBuf,
    /// The cells it was forked from, nearest first, as of the forks ([`cell_dir::ancestry`]).
    pub(super) forked_from: Arc<Vec<(u64, std::path::PathBuf)>>,
    /// Of it and those it was forked from, the public ones, as its directory marked them as it
    /// opened ([`cell_dir::public_cells`]).
    public: Arc<BTreeSet<u64>>,
    /// The same, once it was made public here ([`LiveCell::make_public`]).
    made_public: std::sync::OnceLock<Arc<BTreeSet<u64>>>,
    /// Of a fork of a version, the version and its keys.
    pub(super) forked: Option<local_cell::upload::Forked>,
    /// The cell's uploader to object storage, which opened it, taking its head, or holds its
    /// version: what doc-4's `COMMIT_UPLOADED` commits wait for (TASK-165.9). None of an ephemeral
    /// cell.
    pub(super) uploader: Option<local_cell::upload::Uploader<HostDir>>,
    /// Of an ephemeral cell, its keys held among the host's while it is open, as an uploader holds
    /// a bucket cell's (doc-25, TASK-698.7).
    _keys: Option<bucket_cell::keys::RingHold>,
    /// Held, shared, by writes, which open extents, and alone by a version's making only once
    /// nothing is open, which none comes between ([`LiveCell::at_rest`]).
    pub(super) opening: CellRwLock<()>,
    /// Serializes `make_version` and `drop_versions` source-path bookkeeping (`versions_made`)
    /// without forcing `drop_versions` to hold `opening.write` across bucket RPCs (board 15845).
    /// Always acquired before `opening`.
    pub(super) versions_ops: CellRwLock<()>,
    /// The turns its daemon has taken at making its commits local behind them
    /// ([`LiveCell::flush_turned`]): how a commit's lag is told in turns, which the daemon's
    /// load stretches, rather than in time (TASK-110).
    pub(super) flush_turns: std::sync::atomic::AtomicU64,
    /// What each of its locks is locked through: set by a panic holding one, after which it serves
    /// nothing more (`crate::halt`, TASK-153.16).
    pub(super) halt: Halt,
    /// How its close goes about its last commits.
    last_commits: Arc<last_commits::LastCommits>,
    /// Whether its VM is to open it soon ([`LiveCell::expect_its_vm`]).
    vm_expected: tokio::sync::watch::Sender<bool>,
    /// Whether it is offered to another host ([`LiveCell::offer`]), so that nothing changes it.
    pub(super) offered: tokio::sync::watch::Sender<bool>,
    /// Whether its close began, from when on nothing changes it.
    closing: std::sync::atomic::AtomicBool,
    /// How its close ended, once it did.
    closed: OnceCell<Result<()>>,
    /// The incarnation of the host it was opened on: one gone since, killed, closes nothing, as a
    /// killed process doesn't (board 14567).
    incarnation: node_local::Incarnation,
    /// Test hook: if set, the next [`LiveCell::make_version`] call signals `entered` and awaits
    /// `proceed` right between sampling `self.versions()` and calling `host_cell::made_version_on`
    /// (board 15829, review 469 #2971).
    #[cfg(test)]
    pub(super) before_made_version: std::sync::Mutex<
        Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
    >,
    /// Test observation flag set in [`LiveCell::drop_versions`] only after `versions_ops` is
    /// acquired and right before calling `uploader.drop_versions` (review 515 #3296).
    #[cfg(test)]
    pub(super) drop_reached_uploader: std::sync::atomic::AtomicBool,
    /// Test hook: if set, [`LiveCell::drop_versions`] signals `entered` and awaits `proceed` right
    /// after arming its cancellation-safe cleanup guard and before awaiting `uploader.drop_versions`
    /// (review 518 #3310).
    #[cfg(test)]
    pub(super) before_drop_uploader: std::sync::Mutex<
        Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
    >,
}

/// What a [`LiveCell`] is made of, its directory's cell just opened.
pub(super) struct Parts {
    pub(super) local: Arc<LocalCell<HostDir>>,
    pub(super) bucket: Arc<bucket_cell::object_bucket::ObjectBucket>,
    pub(super) uploader: Option<local_cell::upload::Uploader<HostDir>>,
    /// Of an ephemeral cell, its keys.
    pub(super) keys: Option<bucket_cell::keys::RingHold>,
    /// Of a fork of a version, the version and its keys.
    pub(super) forked: Option<local_cell::upload::Forked>,
}

/// Witness that a cell's standing was checked by [`LiveCell::admit`] before a mutating operation
/// runs (TASK-636, board 2702).
#[must_use]
pub(super) struct Admitted<'a>(&'a LiveCell);

impl Admitted<'_> {
    pub(super) fn local(&self) -> &Arc<LocalCell<HostDir>> {
        &self.0.local
    }

    pub(super) fn uploader(&self) -> Option<&local_cell::upload::Uploader<HostDir>> {
        self.0.uploader.as_ref()
    }
}

impl LiveCell {
    /// The cell of `parts`, just opened at `path` on `host`; closed again if what its directory
    /// says of it can't be read, or its keys were revoked as it opened (`EACCES`).
    pub(super) async fn opened(
        host: Arc<crate::Host>,
        path: &Path,
        parts: Parts,
    ) -> Result<Arc<Self>, Error> {
        let Parts { local, bucket, uploader, keys, forked } = parts;
        let described = async {
            let public = cell_dir::public_cells_async(path).await?;
            Ok::<_, Error>((public, cell_dir::ancestry_async(path).await?))
        };
        let (described, unreadable) = match described.await {
            Ok(described) => (described, None),
            Err(err) => (Default::default(), Some(err)),
        };
        let (public, forked_from) = described;
        let cell = local.description().cell;
        let halt = match &uploader {
            None => Halt::new_ephemeral_on(&host, path, cell),
            Some(_) => Halt::new_on(&host, path, cell),
        };
        let live = Arc::new(Self {
            host,
            local,
            bucket,
            path: path.to_owned(),
            forked_from: Arc::new(forked_from),
            public: Arc::new(public),
            made_public: Default::default(),
            forked,
            uploader,
            _keys: keys,
            opening: CellRwLock::new("opening", ()),
            versions_ops: CellRwLock::new("versions_ops", ()),
            flush_turns: Default::default(),
            halt,
            last_commits: Default::default(),
            vm_expected: tokio::sync::watch::Sender::new(false),
            offered: tokio::sync::watch::Sender::new(false),
            closing: Default::default(),
            closed: OnceCell::new(),
            incarnation: node_local::Incarnation::now(),
            #[cfg(test)]
            before_made_version: std::sync::Mutex::new(None),
            #[cfg(test)]
            drop_reached_uploader: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            before_drop_uploader: std::sync::Mutex::new(None),
        });
        // Close the TOCTOU window between `host_cell::open_on` / `open_ephemeral_on` and
        // registering `halt` in `host.halts` (board 15153, review 288 finding 1648): paired with
        // `bucket::forget_on` / `on_kms_revoked_on`, which publish refusal + revoke rings and run
        // a `SeqCst` fence BEFORE scanning `host.halts`.
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let revoked =
            live.local.keys().is_revoked() || crate::bucket::is_forgotten_on(&live.host, cell);
        match unreadable.or_else(|| revoked.then(|| Errno::EACCES.into())) {
            None => Ok(live),
            Some(err) => {
                // Logged by the close itself; why it closes is its caller's to hear.
                let _ = live.close().await;
                Err(err)
            }
        }
    }

    /// Closes the cell, and returns once it is closed: what it committed uploaded, or as much of it
    /// as its uploader could (`Uploader::stop`), and its directory free to be opened again
    /// (TASK-685.3). Closed once, however many ask: each returns as it ended. Whoever has the cell
    /// still reads and changes nothing of it after. Holds no thread while it waits; a cell dropped
    /// unclosed blocks.
    ///
    /// It fails, closed all the same, if what it committed isn't all local, or its directory isn't
    /// as its next opening would have it. Commits someone was answered for
    /// ([`LiveCell::answers_for_commits`]) it tries to make local for as long as the host's disk may
    /// yet take them ([`last_commits`], board 19668).
    pub async fn close(&self) -> Result<()> {
        // At once, before any wait: what opens the cell again meanwhile waits for it (board 11340).
        self.local.closing();
        self.closing.store(true, std::sync::atomic::Ordering::Release);
        // Boxed (board 16379): a close is a large future, held inline in every caller's otherwise.
        *self.closed.get_or_init(|| Box::pin(self.close_to_end())).await
    }

    /// [`LiveCell::close_first`], and again should a panic cut it short, which fails what it went
    /// through: that closes at once then, and says what is lost, rather than stay in memory of no
    /// use to anyone.
    async fn close_to_end(&self) -> Result<()> {
        let closing = std::panic::AssertUnwindSafe(self.close_first());
        let panic = match futures::FutureExt::catch_unwind(closing).await {
            Ok(closed) => return closed,
            Err(panic) => panic,
        };
        // The simulation's checks panic too, and are to be heard.
        if cfg!(madsim) {
            std::panic::resume_unwind(panic);
        }
        log::error!("cladefs: closing cell {} again, a panic having cut it short", self.cell());
        self.close_first().await
    }

    async fn close_first(&self) -> Result<()> {
        fail::fail_point!("open_cell::closing");
        self.expect_no_vm();
        self.last_commits.make_local(&self.local).await;
        if let Some(uploader) = &self.uploader {
            uploader.stop().await;
        }
        let closed = self.last_commits.close(&self.local).await.map_err(|err| {
            log::error!("cladefs: closing an extent store: {err:#}");
            errno(err)
        });
        self.evict_ephemeral();
        closed
    }

    /// Its VM is to open it soon, as a cell's just made or placed here: what closes it once nobody
    /// has it and all it has is uploaded waits for the VM a while first.
    pub fn expect_its_vm(&self) {
        self.vm_expected.send_replace(true);
    }

    /// Its VM came, or is waited for no longer ([`LiveCell::expect_its_vm`]).
    pub fn expect_no_vm(&self) {
        self.vm_expected.send_replace(false);
    }

    /// Returns once no VM is expected ([`LiveCell::expect_its_vm`]): at once if none is.
    pub async fn vm_not_expected(&self) {
        let mut expected = self.vm_expected.subscribe();
        // The sender is this cell's own, here as long as this is awaited.
        let _ = expected.wait_for(|expected| !expected).await;
    }

    /// Whether its close ended.
    pub fn is_closed(&self) -> bool {
        self.closed.initialized()
    }

    /// Whether it may be used as it is: not closed, nor halted, nor failed, nor its uploader
    /// stopped for good. One that may not is closed, and its cell opened from its bucket again.
    pub fn is_usable(&self) -> bool {
        self.check_live().is_ok()
            && !self.is_closed()
            && !self.is_failed()
            && self.uploading().is_ok()
    }

    /// Of an ephemeral cell, closed, whose extents no other cell reads: takes what is free of its
    /// pages out of the extent cache now.
    fn evict_ephemeral(&self) {
        if self.is_ephemeral() {
            // No caller needs the reclaimed count.
            let _ = self.host.cache().evict_owned_cell(self.cell(), Some(&self.local));
        }
    }

    /// Of it and those it was forked from, the public ones.
    pub(super) fn public(&self) -> &Arc<BTreeSet<u64>> {
        self.made_public.get().unwrap_or(&self.public)
    }

    /// The version it was forked from, or is at, if any.
    pub(super) fn version_origin(&self) -> Option<bucket_cell::layout::Origin> {
        let forked = self.forked.as_ref().map(|forked| forked.origin);
        forked.or_else(|| self.uploader.as_ref()?.at_version_origin())
    }

    /// cladefs: a VM is answered for its commits from now on, `Ordered` ones before they are local:
    /// its daemon's flusher makes them so behind it, and its close those left.
    pub fn answers_for_commits(&self) {
        self.last_commits.answered();
    }

    /// cladefs: has the cell take back what a client's tries wasted of its room, writing again and
    /// again what the disk refuses, if that is much ([`local_cell::LocalCell::take_back_waste`]).
    /// For a client whose root says which of the cell's extents count, as a block device's does:
    /// those it wrote since its last root are committed with no root naming them.
    pub async fn take_back_waste(&self) -> Result<()> {
        self.admit(Changing::Contents)?.local().take_back_waste().await.map_err(errno)
    }

    /// cladefs: its VM goes on from the state the cell opened with, as after a crash, should the
    /// cell have closed without commits before ([`local_cell::Host::lost_commits`]), which its host
    /// remembers no more: once the VM has it, nothing left to fail that would leave it without.
    pub fn goes_on_without_lost(&self) {
        if let Some(lost) = self.local.go_on_without_lost() {
            log::error!("cladefs: opened again to be written, from what is left: {lost}");
        }
    }

    /// cladefs: fails (`EIO`) if the cell closed without commits before, and its VM doesn't have it
    /// yet ([`LiveCell::goes_on_without_lost`]): what works on the cell for another, through this
    /// opening, would take what is left of it for the cell.
    pub fn check_gone_on(&self) -> Result<()> {
        match self.local.lost_before() {
            None => Ok(()),
            Some(lost) => {
                log::error!("cladefs: no VM goes on from what is left of it yet: {lost}");
                Err(Errno::EIO)
            }
        }
    }

    /// cladefs: returns why its close, which may outlive the cell's last holder, can't end for now,
    /// once it can't ([`last_commits`]): for a call that awaits the close and is to be answered
    /// meanwhile. Never, if it isn't stuck.
    pub fn close_stuck(&self) -> impl std::future::Future<Output = Errno> + Send + use<> {
        let last_commits = Arc::clone(&self.last_commits);
        async move { last_commits.stuck().await }
    }

    /// cladefs: where this open cell lives on the host.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// cladefs: what it is, which says what may be done to it ([`CellAccess`]).
    pub fn access(&self) -> CellAccess {
        let at_version =
            self.uploader.as_ref().is_some_and(local_cell::upload::Uploader::is_at_version);
        let role = if at_version { CellRole::Version } else { CellRole::Writer };
        CellAccess { role, public: self.is_public() }
    }

    /// cladefs: halts the open cell, as `why` says, unless it is already: a panic went through it
    /// past its locks, as one serving a request of it, which a panic holding one of them does
    /// itself. It serves nothing more ([`crate::halt`], TASK-153.16).
    // The extent daemon's (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "used only on Linux"))]
    pub fn halt(&self, why: impl FnOnce() -> String) {
        self.halt.halt(why);
    }

    /// cladefs: whether the open cell is halted ([`LiveCell::halt`]) or its at-version reader pin
    /// has expired/been reaped (`ESTALE`): its requests fail with `EIO`, `EACCES` (shredded/forgot),
    /// or `ESTALE` (lost reader pin).
    // The extent daemon's (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "used only on Linux"))]
    pub fn is_halted(&self) -> bool {
        self.halted().is_some()
    }

    /// cladefs: whether the underlying [`LocalCell`] has entered a permanent failed state
    /// (review 288 finding 1655).
    pub fn is_failed(&self) -> bool {
        self.local.is_failed()
    }

    /// cladefs: the errno the open cell's requests fail with, if it is halted or its at-version
    /// reader pin was lost ([`LiveCell::is_halted`]).
    // The extent daemon's (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "used only on Linux"))]
    pub fn halted(&self) -> Option<Errno> {
        if let Some(errno) = self.halt.errno() {
            return Some(errno);
        }
        if self.uploader.as_ref().is_some_and(local_cell::upload::Uploader::is_pin_lost) {
            return Some(Errno::ESTALE);
        }
        None
    }

    /// Checks both cell halt state and expiring version reader-pin liveness.
    pub(super) fn check_live(&self) -> Result<()> {
        self.halted().map_or(Ok(()), Err)
    }

    /// Bucket key of the expiring reader pin held by this at-version open cell, if any.
    pub fn version_pin_key(&self) -> Option<String> {
        self.uploader.as_ref().and_then(local_cell::upload::Uploader::version_pin_key)
    }

    /// Ends the cell in its bucket, as it is in memory still, which goes on as it is should this
    /// fail. Once it returns, the cell is no more anywhere, whatever of it is uploaded: nobody takes
    /// it again, and its own uploader, if it goes on, finds it so. `EBUSY` for an ephemeral cell that
    /// another host has, or is getting, and `ESTALE` for a persistent one placed later elsewhere. A
    /// cell at a version is another's, and only its own copy here goes.
    pub async fn delete(&self) -> Result<(), Error> {
        failpoint!("delete::elsewhere");
        let deleted = match &self.uploader {
            Some(uploader) => uploader.delete().await,
            None => {
                host_cell::end_ephemeral(&self.host, &self.path, &self.bucket, self.cell()).await
            }
        };
        deleted.map_err(crate::bucket::failed)
    }

    /// Has its close, to come or under way, upload nothing more: what it hasn't goes on elsewhere.
    pub fn cut_short(&self) {
        if let Some(uploader) = &self.uploader {
            uploader.cut_short();
        }
    }

    /// Has its close, to come or under way, leave its last commits as they are, neither uploaded nor
    /// local: the cell is deleted, and nobody needs them.
    pub fn give_up(&self) {
        self.cut_short();
        self.last_commits.give_up();
    }

    /// The number of the open cell's latest commit.
    pub fn committed(&self) -> Result<u64> {
        self.local.last_commit().map_err(errno)
    }

    /// cladefs: whether this open cell is a host-local ephemeral cell (doc-25).
    pub fn is_ephemeral(&self) -> bool {
        self.local.is_ephemeral()
    }

    /// cladefs: the kind of cell this open cell serves (`Sqlite`, `Memory`, or `Disk`).
    pub fn kind(&self) -> Option<Kind> {
        self.local.kind()
    }

    /// cladefs: quiesces an ephemeral cell for a host-local VM snapshot: verifies no extent is
    /// open (`EBUSY` otherwise), flushes every ordered commit durably to the host's disk, folds
    /// closed segments into its local checkpoint (punching freed runs), and returns the latest
    /// commit number to guard stale restores (`EEXIST`). `EINVAL` for a bucket-backed cell.
    pub async fn quiesce_ephemeral(&self) -> Result<u64, Error> {
        let admitted = self.admit(Changing::Cell)?;
        if !self.is_ephemeral() {
            return Err(Errno::EINVAL.into());
        }
        self.at_rest(&admitted, async {
            let committed = self.make_local().await?;
            self.local.checkpoint(true).await.map_err(Error::new)?;
            Ok(committed)
        })
        .await
    }

    /// cladefs: the bucket the open cell's description names, which its cell is kept in: what its
    /// daemon attaches it to (TASK-165.6).
    pub fn bucket(&self) -> &Arc<bucket_cell::object_bucket::ObjectBucket> {
        &self.bucket
    }

    /// cladefs: its open cell, for tests of what it holds and madsim reopening checks (board 15215).
    #[cfg(any(test, feature = "testing", madsim))]
    pub fn local(&self) -> &Arc<LocalCell<HostDir>> {
        &self.local
    }

    /// cladefs: the open cell's uploader, if it has one.
    #[cfg(test)]
    pub fn uploader(&self) -> Option<&local_cell::upload::Uploader<HostDir>> {
        self.uploader.as_ref()
    }

    /// cladefs: whether its open cell's map of the extents the bucket holds of its cell is
    /// `other`'s, one map shared (`local_cell::LocalCell::shares_extents_with`, TASK-453).
    #[cfg(test)]
    pub fn shares_extents_with(&self, other: &Self) -> bool {
        self.local.shares_extents_with(&other.local).unwrap()
    }

    /// cladefs: of a fork of a version, the version and its keys, as its uploader says them
    /// (`Uploader::forked_from`): for tests of its read evidence.
    #[cfg(any(test, feature = "testing"))]
    pub fn forked_from(&self) -> Option<local_cell::upload::Forked> {
        self.uploader.as_ref()?.forked_from()
    }

    /// cladefs: `extent`'s length, and whether it is open, if its open cell holds it, as reads ask
    /// (`local_cell::LocalCell::extent`); and as traces of reads name it (TASK-702.1).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "used only on Linux"))]
    pub fn stored_extent(&self, extent: ExtentId) -> Result<Option<(u64, bool)>> {
        self.check_live()?;
        self.local.extent(extent).map_err(errno)
    }

    /// The cell whose extents the guest mints, by its ID, in its cell (lock-free, review 494
    /// #3103).
    pub fn cell(&self) -> CellId {
        self.local.cell()
    }

    /// Holds the underlying `LocalCell::state` lock for tests verifying lock-free metrics paths
    /// (review 494 #3103).
    #[cfg(feature = "tests-kms")]
    pub fn hold_state_for_test(&self) -> impl Drop + '_ {
        self.local.hold_state_for_test()
    }

    /// The initial taking's holder ID of this open cell's bucket uploader, if any (review 444
    /// #2812).
    pub fn holder(&self) -> Option<u64> {
        self.uploader.as_ref().and_then(local_cell::upload::Uploader::initial_holder)
    }

    /// cladefs: the bytes the cell's files take of the host's disk, as its open cell's footprint
    /// counts them: what is not acknowledged in the bucket yet, and the open segment (doc-22).
    pub fn disk_bytes(&self) -> u64 {
        self.local.dir().footprint().bytes()
    }

    /// cladefs: what the cell is charged against its host disk's allowance and its tenant's limit
    /// and share: what its files take, what its own work may still add for them, by how it frames
    /// and seals ([`local_cell::footprint::Reserve`]), and its writes admitted not yet landed
    /// (doc-22, board 14868).
    pub fn disk_charged(&self) -> u64 {
        self.local.dir().footprint().charged()
    }

    /// Lets disk metrics sample the current allotment without keeping the cell
    /// or its footprint alive across detach.
    pub fn disk_footprint(&self) -> std::sync::Weak<local_cell::footprint::Footprint> {
        Arc::downgrade(self.local.dir().footprint())
    }

    /// cladefs: grants the cell's guest `ceiling` bytes to hold, as `INFO`'s `used` counts them:
    /// its writes within it are never refused for room after (doc-4's `RESERVE`, board 14982).
    /// `ENOSPC` if the cell's disk, or its tenant's limits, have no room for it, the grant as it
    /// was; none at 0.
    pub fn grant(&self, ceiling: u64) -> Result<()> {
        let _admitted = self.admit(Changing::Contents)?;
        self.local.grant(ceiling).map_err(errno)
    }

    /// cladefs: what the cell's guest was granted to hold, if anything (board 14982).
    pub fn granted(&self) -> Result<Option<u64>> {
        self.check_live()?;
        self.local.granted().map_err(errno)
    }

    /// What the open cell holds (`INFO`).
    pub fn info(&self) -> Result<ExtentInfo> {
        self.check_live()?;
        let info = self.local.info().map_err(errno)?;
        // cladefs: from its writer's range, with an uploader (doc-7, The head).
        let floor = self.uploader.as_ref().map_or(0, local_cell::upload::Uploader::next_sequence);
        Ok(ExtentInfo {
            capacity: info.capacity,
            used: info.used,
            available: info.available,
            next_sequence: info.next_sequence,
            sequence_floor: floor,
        })
    }

    /// All live extents of this cell with sequence number `>= since` (review 541 #3504, review 550
    /// #3554).
    pub fn live_extents_since(&self, since: u64) -> Result<Vec<ExtentId>> {
        self.check_live()?;
        self.local.live_extents_since(since).map_err(errno)
    }

    /// Up to `limit` sorted sequence numbers of live extents owned by this cell with
    /// `sequence >= since` (review 550 #3555).
    pub fn live_extents_since_page(&self, since: u64, limit: usize) -> Result<Vec<u64>> {
        self.check_live()?;
        self.local.live_extents_since_page(since, limit).map_err(errno)
    }

    /// cladefs: what its cell holds, the bytes (TASK-49) and the number of its extents (TASK-454),
    /// and whose: its cell's own, or inherited. Kept on as they change, not counted now: as cheap
    /// as [`LiveCell::info`], however many extents it holds.
    pub fn holding(&self) -> Result<CellHolding> {
        self.check_live()?;
        let info = self.local.info().map_err(errno)?;
        Ok(CellHolding {
            bytes: Whose { own: info.own, inherited: info.inherited },
            extents: Whose { own: info.own_extents, inherited: info.inherited_extents },
        })
    }

    /// Stages purely in-memory quota headroom up to `capacity` for an in-flight disk growth so
    /// copy-on-write metadata and dirty-page writes during the growth never hit `ENOSPC` under the
    /// old quota while the next root-bearing commit atomically persists both the new root and the
    /// new capacity together (board 15661, hotbed review 428 #2675/#2676).
    pub fn stage_capacity_growth(
        &self,
        capacity: u64,
    ) -> Result<Option<local_cell::CapacityGrowth<HostDir>>> {
        let admitted = self.admit(Changing::Capacity)?;
        admitted.local().stage_capacity_growth(capacity).map_err(errno)
    }

    /// Sets the most bytes the open cell's extents may hold, in a commit of its own: grows it, or
    /// shrinks it no lower than what its extents hold (`ENOSPC`). The guest's filesystem, which may
    /// hold more, agrees to a shrink first (the extent daemon's `RESIZE` asks it). Returns once the
    /// commit is Wal or Local, as the cell's level says ([`LiveCell::make_wal_or_local`]).
    pub async fn set_capacity(&self, capacity: u64) -> Result<()> {
        // Whoever has it open: its VM's writer, one that only reads it, or the daemon for another.
        self.check_gone_on()?;
        let admitted = self.admit(Changing::Capacity)?;
        admitted.local().set_capacity(capacity).await.map_err(errno)?;
        self.make_wal_or_local().await
    }

    /// cladefs: `Ok` if the open cell takes a request changing `what` of it: the one gate every
    /// such request passes first, each refused for the same reasons, the first that holds: the open
    /// cell closed, halted ([`crate::halt`]), which serves nothing more; offered to another host
    /// ([`LiveCell::offer`]), which would lack the change; its role ([`CellAccess`]);
    /// or its uploader failed for good ([`LiveCell::uploading`]), whose open cell's commits, and
    /// what they would hold, are its cell's no more (doc-4: `EROFS` on `WRITE`, `FREE` and `COMMIT`
    /// once another host took the head). Requests passing their own checks, each its own, let a
    /// halted open cell resize (TASK-611), a fenced one commit (TASK-550) and make versions
    /// (TASK-612).
    pub(super) fn admit(&self, what: Changing) -> Result<Admitted<'_>> {
        if self.closing.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Errno::EBADF);
        }
        self.check_live()?;
        if self.is_offered() {
            return Err(Errno::EBUSY);
        }
        let access = self.access();
        match what {
            Changing::Contents => access.may_write(),
            Changing::Capacity => access.may_resize(),
            Changing::Versions => access.may_version(),
            Changing::Cell => access.may_manage(),
        }?;
        self.uploading()?;
        Ok(Admitted(self))
    }

    /// Places the cell, as it is in memory, at the placement whose fencing token is `token`, which
    /// its directory and then its head say from then on, so that no host of an earlier placement
    /// takes it: its writer writes on. `ESTALE`, and nothing changed, if a later placement has it;
    /// `EROFS` if another host has taken it; `ENOTSUP` of a cell its bucket doesn't keep.
    pub async fn place(&self, token: u64) -> Result<(), Error> {
        let admitted = self.admit(Changing::Cell)?;
        let uploader = admitted.uploader().ok_or(Errno::ENOTSUP)?;
        let place =
            || local_cell::place_open_cell(self.host.local(), admitted.local(), token, false);
        host_fs::blocking_async(place).await.map_err(Error::new)?;
        uploader.place(token).await.map_err(crate::bucket::failed)
    }

    /// The level of the durability its `fsync`s wait for, which its bucket's head says of it.
    pub fn level(&self) -> bucket_cell::layout::Fsync {
        match self.uploader.as_ref().is_some_and(local_cell::upload::Uploader::waits_for_wal) {
            true => bucket_cell::layout::Fsync::Wal,
            false => bucket_cell::layout::Fsync::Ordered,
        }
    }

    /// cladefs: `Ok` unless the open cell's uploader stopped, failed: the open cell's commits are
    /// its cell's no more, as once a later placement took its cell (`EROFS`, TASK-364), so nothing
    /// changes it from then on ([`LiveCell::admit`]).
    pub fn uploading(&self) -> Result<()> {
        match self.uploader.as_ref().and_then(|uploader| uploader.failed()) {
            Some(failure) => Err(upload_errno(failure)),
            None => Ok(()),
        }
    }

    /// The root as of the last commit, empty if none set one (`ROOT`).
    pub fn root(&self) -> Result<Vec<u8>> {
        self.check_live()?;
        self.local.root().map_err(errno)
    }

    /// cladefs: runs `then` once nothing is open, and none comes between: `EBUSY` with an extent
    /// open. Private pages, whose bytes no extent holds (TASK-203, backlog doc-13), are its VM
    /// process's, which refuses its snapshot while it holds any, before it asks for the version
    /// (doc-26).
    pub(super) async fn at_rest<T>(
        &self,
        _admitted: &Admitted<'_>,
        then: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let _admitted = self.admit(Changing::Cell)?;
        let _opening = self.opening.write(&self.halt).await?;
        if !self.is_quiescent()? {
            let open = "changes since the last commit are uncommitted (an extent open, a free)";
            return Err(Error::new(anyhow::Error::new(Errno::EBUSY).context(open)));
        }
        then.await
    }

    /// cladefs: whether the open cell holds what `other` does, as of their last commits: the same
    /// root, and the same extents, of the same lengths, its ancestors' among them. As an open cell
    /// a version was taken of does, written nothing since, and a fork of the version that wrote
    /// nothing: what a VM restored from a snapshot at the version may run on, its memory the
    /// version's (TASK-194).
    pub fn holds_what(&self, other: &LiveCell) -> Result<bool> {
        self.check_live()?;
        other.check_live()?;
        let held = |local: &LocalCell<HostDir>| -> anyhow::Result<_> {
            Ok((local.root()?, local.extents()?))
        };
        Ok(held(&self.local).map_err(errno)? == held(&other.local).map_err(errno)?)
    }

    /// Whether `self` still holds every extent `other` holds, at the same lengths (review 423
    /// #2629): required before an O(1) equal-`Ref` subtree comparison may skip reading leaf
    /// extents in `self`.
    pub fn holds_extents_of(&self, other: &LiveCell) -> Result<bool> {
        self.check_live()?;
        other.check_live()?;
        let mine: std::collections::HashSet<(ExtentId, u64)> =
            self.local.extents().map_err(errno)?.into_iter().collect();
        let theirs = other.local.extents().map_err(errno)?;
        Ok(theirs.iter().all(|entry| mine.contains(entry)))
    }

    /// Check every inherited extent before skipping an equal disk subtree.
    pub fn matches_version(
        &self,
        version: &crate::read_only::VersionReader,
        exact: bool,
    ) -> Result<bool> {
        self.check_live()?;
        version.check_live()?;
        let mine: std::collections::HashSet<_> =
            self.local.extents().map_err(errno)?.into_iter().collect();
        if exact && (mine.len() != version.extents().len() || self.root()? != version.root()?) {
            return Ok(false);
        }
        Ok(version.extents().all(|entry| mine.contains(&entry)))
    }

    /// Whether nothing is open: nothing changed since the last commit, no extent written nor a free
    /// uncommitted, which a fork of the open cell as of that commit would not hold; as with its
    /// guest's filesystem frozen, a version a snapshot of its VM is taken at (board 14745).
    pub fn is_quiescent(&self) -> Result<bool> {
        // cladefs: not, as far as anyone knows, once a panic went through it (`crate::halt`).
        self.check_live()?;
        self.local.at_rest().map_err(errno)
    }

    /// cladefs: makes the cell public, and those it inherited from (TASK-43): a base,
    /// which every tenant forks, whose extents' pages, and its ancestors', are of the default
    /// arena of physical memory, which every tenant's VM processes hold read-only.
    /// Open cells opened since take it so; a tenant opens no public open cell itself, only forks of
    /// it.
    pub fn make_public(&self) -> Result<()> {
        let admitted = self.admit(Changing::Cell)?;
        let ancestry = self.ancestry();
        cell_dir::mark_public_on(self.host.local(), admitted.local().dir().path(), &ancestry)?;
        self.made_public
            .get_or_init(|| Arc::new(self.public.iter().copied().chain(ancestry).collect()));
        Ok(())
    }

    /// cladefs: the cell, and those it inherited from, nearest first.
    pub fn ancestry(&self) -> Vec<u64> {
        let inherited = self.forked_from.iter().map(|(cell, _)| *cell);
        std::iter::once(self.cell().id).chain(inherited).collect()
    }

    /// cladefs: whether the cell is public ([`LiveCell::make_public`]).
    pub fn is_public(&self) -> bool {
        self.public().contains(&self.cell().id)
    }
}

// Closing it frees its cell to be opened again, though caches of its extents may hold its local cell
// still, to read them.
impl Drop for LiveCell {
    fn drop(&mut self) {
        // As the daemon closes its cells (TASK-685.3).
        if self.is_closed() {
            return;
        }
        // The daemon closes every cell it has, awaited: under madsim, one dropped open is one it let
        // go of where it couldn't wait (doc-24); but for its host's dying, killed, which closes
        // nothing, as a process killed doesn't; nor one of an incarnation killed since, whose tasks
        // the simulation may drop only as the host started again (`node_local::Incarnation`, board
        // 14567).
        if cfg!(madsim) && self.incarnation.is_gone() {
            return;
        }
        // Under madsim or Falsim coverage builds (`falsim_cov`, board 15732), dropping a cell
        // unclosed is a daemon lifecycle bug.
        if (cfg!(madsim) || cfg!(falsim_cov)) && !std::thread::panicking() {
            bucket_cell::buggify::always_fail(
                "open_cell_dropped_open",
                &format!("an open cell dropped open: {}", self.path.display()),
            );
            panic!(
                "an open cell dropped open, {}: the daemon closes its open cells \
                 (LiveCell::close)",
                self.path.display()
            );
        }
        #[cfg(any(test, feature = "testing"))]
        UNCLOSED_DROPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Its uploader first, which closes its open segment, uploads what it made local and stops
        // (TASK-192); then the cell. Closing from the first: what waits for the close, as a fork of
        // a version it made does, waits for its uploads too (TASK-644).
        self.local.closing();
        fail::fail_point!("open_cell::closing");
        drop(self.uploader.take());
        // Dropped unclosed, outside the simulation, closed here, waiting on the dropping thread, as
        // its uploader's drop waits (board 2944).
        if let Err(err) = local_cell::wait_here(self.last_commits.close_once(&self.local)) {
            log::error!("cladefs: closing an extent store: {err:#}");
        }
        self.evict_ephemeral();
    }
}

/// Counts cells dropped without calling [`LiveCell::close`] (native fallback path), letting native
/// tests verify that what closed a cell awaited its close rather than relying on synchronous `Drop`
/// (board 15704, review 437 #2771).
#[cfg(any(test, feature = "testing"))]
static UNCLOSED_DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(test, feature = "testing"))]
pub fn unclosed_drops() -> usize {
    UNCLOSED_DROPS.load(std::sync::atomic::Ordering::Relaxed)
}
