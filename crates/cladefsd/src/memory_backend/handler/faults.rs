// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Serving the VM's userfaultfd: reading its faults and installing pages.

use super::*;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) enum RefetchPolicy {
    /// Install only pages already present in the extent cache, returning `Some((offset, len))`
    /// on the first miss so the caller can requeue asynchronously.
    PresentOnly,
    /// Synchronously bring in missing parts from storage via `self.runtime.block_on`.
    SyncRefetch,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) enum WakePolicy {
    /// Let `UFFDIO_CONTINUE` / `UFFDIO_COPY` wake parked faulting threads immediately.
    Wake,
    /// Pass `DONTWAKE` so the caller wakes the range once post-install checks complete.
    DontWake,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) struct InstallOptions {
    pub(super) refetch: RefetchPolicy,
    pub(super) wake: WakePolicy,
    pub(super) write_protect: bool,
    pub(super) stale_fallback: bool,
    /// No fault waits for these pages, so that none of them ends the VM, nor holds up the fault
    /// they come with: one whose mapping the VM process has replaced since is left to it. The rest
    /// are given up at one the host has no memory to bring back from swap, at one that would have
    /// to be copied, and while the process's mappings change.
    pub(super) ahead: bool,
}

/// Address spans of a region needed for UFFD teardown (`base`, `size`, and layout spans) so an
/// async exit-fence task can hold `Box<dyn Userfaultfd>` without retaining open cells or disks.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub(super) struct UffdRegionSpans {
    pub(super) base: u64,
    pub(super) size: u64,
    pub(super) layout_spans: Vec<(u64, u64)>,
}

#[cfg(target_os = "linux")]
impl UffdRegionSpans {
    pub(super) fn of_regions(regions: &[Region]) -> Vec<Self> {
        regions
            .iter()
            .filter(|r| r.described.size > 0)
            .map(|r| Self {
                base: r.described.base_host_virt_addr,
                size: r.described.size as u64,
                layout_spans: r.layout.0.iter().map(|(&start, &(len, _))| (start, len)).collect(),
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
/// Unregisters every UFFD range across `spans` (falling back to individual layout spans if a
/// region contains an incompatible sub-VMA) and explicitly calls `UFFDIO_WAKE` afterward.
///
/// Explicit `UFFDIO_WAKE` after `UFFDIO_UNREGISTER` is required even on kernels where
/// `UFFDIO_UNREGISTER` wakes `VM_UFFD_MISSING` waiters: kernels before Linux commit `3afb19d68cc5`
/// (e.g. Ubuntu `7.0.0-44-generic` and `6.12`/`6.14`/`6.18` before backport) do not wake
/// `VM_UFFD_WP` or `VM_UFFD_MINOR` waiters on `UFFDIO_UNREGISTER`, and kernels before
/// `35f7ecd55ce7` can race per-VMA fault locking against the wakeup inside `userfaultfd_unregister`
/// (board #19695).
pub(super) fn unregister_and_wake_spans(
    uffd: &dyn Userfaultfd,
    spans: &[UffdRegionSpans],
    extra_page: Option<(u64, u64)>,
) {
    for region in spans {
        if region.size == 0 {
            continue;
        }
        if uffd.unregister(region.base, region.size).is_err() {
            for &(start, len) in &region.layout_spans {
                if len > 0 {
                    // Best-effort teardown: peer's mm or VMA may already be gone.
                    let _ = uffd.unregister(region.base + start, len);
                }
            }
        }
        // Best-effort wake of any MISSING/WP/MINOR waiters already parked on `fault_*wqh`.
        let _ = uffd.wake(region.base, region.size);
    }
    if let Some((addr, len)) = extra_page
        && len > 0
    {
        // Best-effort teardown of a faulted page outside a known region span.
        let _ = uffd.unregister(addr, len);
        // Best-effort wake of any waiter parked on the faulted page.
        let _ = uffd.wake(addr, len);
    }
}

#[cfg(target_os = "linux")]
/// Fences a peer before removing its lazy UFFD fault handling.
///
/// - Same-process test peers (`is_self`), peers that already closed their memory backend socket
///   (`peer_disconnected`, e.g. clean VM shutdown), and already-exited peers (`has_exited`) do not
///   need `SIGKILL` — sending `SIGKILL` to a peer that cleanly shut down its backend socket would
///   kill it with signal 9 before it finishes exiting cleanly.
/// - Still-connected live external peers receive `SIGKILL` (retrying transient `EINTR`/`EAGAIN`
///   briefly).
///   - `Ok(())`, `ESRCH`, or a concurrent exit confirms termination is initiated or complete, so
///     the caller may immediately run `UFFDIO_UNREGISTER` + `UFFDIO_WAKE` without waiting for
///     exit (a vCPU blocked in `kvm_clear_async_pf_completion_queue -> cancel_work_sync` cannot
///     exit until `unregister_and_wake_spans` wakes its parked `async_pf_execute` kworker).
///   - Any other error (`EPERM`, etc.) returns `Err(err)` so the caller retains UFFD fault
///     handling until termination succeeds or the peer exits.
pub(super) fn fence_peer_for_uffd_teardown(
    is_self: bool,
    peer_disconnected: bool,
    has_exited: impl Fn() -> bool,
    mut kill: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    if is_self || peer_disconnected || has_exited() {
        return Ok(());
    }
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ATTEMPTS {
        match kill() {
            Ok(()) => return Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) || has_exited() => return Ok(()),
            Err(err)
                if matches!(err.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN))
                    && attempt + 1 < MAX_ATTEMPTS => {}
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop returns on final attempt")
}

#[cfg(target_os = "linux")]
/// Runs [`fence_peer_for_uffd_teardown`] and, when fenced, immediately unregisters, wakes, and
/// drops `uffd` (returning `None`). When fencing fails on a still-live peer, logs the error and
/// returns `Some(uffd)` untouched so fault handling stays intact until the peer exits.
pub(super) fn teardown_uffd_with_fence(
    is_self: bool,
    peer_disconnected: bool,
    has_exited: impl Fn() -> bool,
    kill: impl FnMut() -> std::io::Result<()>,
    uffd: Box<dyn Userfaultfd>,
    spans: &[UffdRegionSpans],
    extra_page: Option<(u64, u64)>,
) -> Option<Box<dyn Userfaultfd>> {
    match fence_peer_for_uffd_teardown(is_self, peer_disconnected, has_exited, kill) {
        Ok(()) => {
            unregister_and_wake_spans(&*uffd, spans, extra_page);
            drop(uffd);
            None
        }
        Err(err) => {
            log::error!(
                "cladefsd: refusing to unregister userfaultfd while live peer could not be \
                 fenced with SIGKILL: {err}"
            );
            Some(uffd)
        }
    }
}

#[cfg(target_os = "linux")]
/// Retains `uffd` (keeping UFFD fault handling intact so live vCPUs cannot resolve unregistered
/// pages as zeros or lose write protection) until `peer` exits or a retried `SIGKILL` succeeds,
/// then unregisters, wakes, and drops `uffd`.
fn fence_uffd_until_exit(
    runtime: &tokio::runtime::Handle,
    peer: Peer,
    uffd: Box<dyn Userfaultfd>,
    spans: Vec<UffdRegionSpans>,
    extra_page: Option<(u64, u64)>,
) {
    runtime.spawn(async move {
        const RETRY_INTERVAL: Duration = Duration::from_millis(100);
        let mut logged_wait_err = false;
        loop {
            if fence_peer_for_uffd_teardown(false, false, || peer.has_exited(), || peer.kill())
                .is_ok()
            {
                unregister_and_wake_spans(&*uffd, &spans, extra_page);
                drop(uffd);
                return;
            }
            match tokio::time::timeout(RETRY_INTERVAL, peer.exited()).await {
                Ok(Ok(())) => {
                    unregister_and_wake_spans(&*uffd, &spans, extra_page);
                    drop(uffd);
                    return;
                }
                Ok(Err(err)) => {
                    if !logged_wait_err {
                        log::warn!(
                            "cladefsd: waiting for unfenced lazy VM {} to exit: {err}; retrying",
                            peer.pid()
                        );
                        logged_wait_err = true;
                    }
                    tokio::time::sleep(RETRY_INTERVAL).await;
                }
                // Retry timeout elapsed: loop back to re-check peer exit and retry SIGKILL.
                Err(_) => {}
            }
        }
    });
}

impl Vm {
    /// Waits a while for a fault, which it serves, or the reader's bell, which it silences: whether
    /// it served a fault.
    /// Polls `uffd` non-blockingly for one ready vCPU fault without draining the bell (review 318
    /// #1842).
    #[cfg(target_os = "linux")]
    pub(super) fn poll_fault(&mut self) -> Result<bool, Error> {
        match &self.filling {
            Filling::Faults(uffd) => {
                match uffd.next(0, None).map_err(|e| Error::io("its faults", e))? {
                    Next::Fault(fault) => {
                        self.fault(fault)?;
                        Ok(true)
                    }
                    Next::Event | Next::Also | Next::Nothing => Ok(false),
                }
            }
            Filling::Closed | Filling::Eager => Ok(false),
        }
    }

    pub(super) fn wait_timeout(&mut self, timeout_ms: i32) -> Result<bool, Error> {
        match &self.filling {
            #[cfg(target_os = "linux")]
            Filling::Faults(uffd) => {
                match uffd
                    .next(timeout_ms, Some(self.window_dispatch.bell.fd()))
                    .map_err(|e| Error::io("its faults", e))?
                {
                    Next::Fault(fault) => {
                        self.fault(fault)?;
                        return Ok(true);
                    }
                    // Rung as the reader passed an event on: what shortens the wait for it.
                    Next::Also => self.window_dispatch.bell.answer(),
                    Next::Event | Next::Nothing => {}
                }
            }
            // Nothing faults: what it waits for is the reader's.
            #[cfg(target_os = "linux")]
            Filling::Closed => {
                self.window_dispatch
                    .bell
                    .wait(timeout_ms)
                    .map_err(|err| Error::io("its bell", err))?;
            }
            Filling::Eager => {
                self.window_dispatch
                    .bell
                    .wait(timeout_ms)
                    .map_err(|err| Error::io("its bell", err))?;
            }
        }
        Ok(false)
    }

    /// Fences a still-connected live peer, then unregisters, wakes, and closes `uffd` (or defers
    /// closing it to an async exit fence if `SIGKILL` fails on a still-live external peer).
    #[cfg(target_os = "linux")]
    pub(super) fn teardown_uffd(
        &self,
        uffd: Box<dyn Userfaultfd>,
        extra_page: Option<(u64, u64)>,
        peer_disconnected: bool,
    ) {
        let spans = UffdRegionSpans::of_regions(&self.regions);
        if let Some(retained) = teardown_uffd_with_fence(
            self.peer.is_self(),
            peer_disconnected,
            || self.peer.has_exited(),
            || self.peer.kill(),
            uffd,
            &spans,
            extra_page,
        ) {
            fence_uffd_until_exit(&self.runtime, self.peer.clone(), retained, spans, extra_page);
        }
    }

    /// Unregisters and wakes every VM region on a `Faults` userfaultfd before closing our copy of
    /// the descriptor once `self.gone` is observed.
    #[cfg(target_os = "linux")]
    pub(super) fn close_uffd_on_dead_peer(&mut self) {
        self.close_uffd_for_teardown(self.gone.load(Ordering::Acquire));
    }

    /// Unregisters and wakes every VM region on a `Faults` userfaultfd before closing our copy of
    /// the descriptor during teardown.
    ///
    /// When `peer_disconnected` is false (daemon-initiated teardown such as drain or fatal handler
    /// error), fences any still-live external lazy peer with `SIGKILL` BEFORE unregistering UFFD
    /// so no live vCPU can resume on an unregistered anonymous page as zeros or lose write
    /// protection. When `peer_disconnected` is true (peer already closed its memory backend socket
    /// or exited), skips `SIGKILL` so a cleanly shutting-down VM process exits with status 0 while
    /// still unregistering and waking UFFD so no KVM `async_pf_execute` kworker can wedge in
    /// `handle_userfault` while Firecracker holds its dup fd open (review 1511 #6407, review 1513
    /// #6419, board #19695).
    #[cfg(target_os = "linux")]
    pub(super) fn close_uffd_for_teardown(&mut self, peer_disconnected: bool) {
        if matches!(self.filling, Filling::Faults(_)) {
            let Filling::Faults(uffd) = std::mem::replace(&mut self.filling, Filling::Closed)
            else {
                unreachable!("matched Filling::Faults above");
            };
            self.teardown_uffd(uffd, None, peer_disconnected);
        }
        self.window_dispatch.pending_faults.clear();
    }

    /// Its userfaultfd, which a VM process filled lazily has. After [`Self::close_uffd_on_dead_peer`],
    /// returns [`uffd::Closed`] so any in-progress caller fails cleanly with `EPIPE` instead of
    /// panicking in `unreachable!` (review 1513 #6419).
    #[cfg(target_os = "linux")]
    pub(super) fn uffd(&self) -> &dyn Userfaultfd {
        match &self.filling {
            Filling::Faults(uffd) => &**uffd,
            Filling::Closed => &uffd::Closed,
            Filling::Eager => unreachable!("a userfaultfd's call for a VM process with none"),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn check_uffd_retry_stop(
        daemon: &crate::Daemon,
        gone: &AtomicBool,
    ) -> Result<(), Error> {
        if crate::drain::draining(daemon) {
            return Err(Error::cancelled("the daemon drains"));
        }
        if gone.load(Ordering::Acquire) {
            return Err(Error::peer_gone("the VM process went"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn with_uffd_ops<T>(
        &mut self,
        f: impl FnOnce(&mut uffd::Ops<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let uffd: &dyn Userfaultfd = match &self.filling {
            Filling::Faults(uffd) => &**uffd,
            Filling::Closed => &uffd::Closed,
            Filling::Eager => unreachable!("a userfaultfd's call for a VM process with none"),
        };
        let daemon = self.tenant.daemon();
        let gone = &self.gone;
        let mut check_stop = || Self::check_uffd_retry_stop(daemon, gone);
        let mut ops = uffd::Ops::new(
            uffd,
            &mut self.window_dispatch.pending_faults,
            Instant::now() + ANSWER,
            &mut check_stop,
        );
        f(&mut ops)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn uffd_copy(
        &mut self,
        start: u64,
        bytes: &[u8],
        install: uffd::Install,
        what: &str,
    ) -> Result<(), Error> {
        self.with_uffd_ops(|ops| ops.copy(start, bytes, install, what))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn uffd_writeprotect(
        &mut self,
        start: u64,
        len: u64,
        protected: bool,
        what: &str,
    ) -> Result<(), Error> {
        self.with_uffd_ops(|ops| ops.writeprotect(start, len, protected, what))
    }

    /// Lists every node of its guest memory resolved, ahead of any touch, for a VM process with no
    /// userfaultfd, which nothing of its memory may be missing for (board 15017).
    pub(super) fn list_resolved(&mut self) -> Result<(), Error> {
        for index in 0..self.regions.len() {
            let described = &self.regions[index].described;
            if described.pmem_id.is_some() || described.size == 0 {
                continue;
            }
            let last = described.size as u64 - 1;
            for node in self.node_of(index, 0)..=self.node_of(index, last) {
                self.map_node(index, node)?;
            }
        }
        Ok(())
    }

    /// Resolves `fault`: of a lazy range of guest memory, the image's node around it mapped, its
    /// pages installed, and every fault on the node woken; of a node mapped, its page installed if
    /// a file entry maps it, and the fault woken. A fault this reads may be one woken already: a
    /// second of a node, before its map, on a page the map installed, or zeros.
    #[cfg(target_os = "linux")]
    pub(super) fn fault(&mut self, fault: Fault) -> Result<(), Error> {
        if let Some(action) = self.check_reclaim_wp(&fault) {
            if let Some(force_wp) = action {
                return self.fault_sync_wp(fault, force_wp);
            }
            return Ok(());
        }
        self.fault_inner(fault, true, Instant::now(), false, false)?;
        Ok(())
    }

    /// Synchronous variant of [`Vm::fault`] for nested wait loops (`run_copy_task`,
    /// `wait_for_flush_condition`, `wait_for_vq_reply`, `settle_active_reclaim`) so copy faults
    /// never deadlock waiting on `cold_done_rx` and barrier waits never admit new asynchronous
    /// cold faults (review 380 #2292 & #2294, board 16661).
    #[cfg(target_os = "linux")]
    pub(super) fn fault_sync(&mut self, fault: Fault) -> Result<(), Error> {
        if let Some(action) = self.check_reclaim_wp(&fault) {
            if let Some(force_wp) = action {
                return self.fault_sync_wp(fault, force_wp);
            }
            return Ok(());
        }
        self.fault_inner(fault, false, Instant::now(), true, false)?;
        Ok(())
    }

    /// Synchronous variant of [`Vm::fault`] that installs non-WP faults write-protected when
    /// `force_wp` is true, preserving a UFFD-WP freeze during `reclaim_disk_private` (board 15781).
    #[cfg(target_os = "linux")]
    pub(super) fn fault_sync_wp(&mut self, fault: Fault, force_wp: bool) -> Result<(), Error> {
        self.fault_inner(fault, false, Instant::now(), true, force_wp)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn fault_inner(
        &mut self,
        fault: Fault,
        allow_async: bool,
        admitted_at: Instant,
        lookahead_observed: bool,
        force_wp: bool,
    ) -> Result<FaultOutcome, Error> {
        bucket_cell::buggify::maybe_yield_sync("mem::uffd_fault");
        let ps = page_size();
        let address = fault.address & !(ps - 1);
        let index = (self.regions.iter())
            .position(|r| {
                let base = r.described.base_host_virt_addr;
                (base..base + r.described.size as u64).contains(&address)
            })
            .ok_or_else(|| Error::protocol(format!("a fault at {address:#x}, in no region")))?;
        let offset = address - self.regions[index].described.base_host_virt_addr;
        // A late-arriving stale fault on a detached window or unmapped `VmaKind::None` span
        // (unregistered from userfaultfd) has no VMA left to unprotect; wake any thread parked in
        // `handle_userfault` and drop the fault rather than failing with `ENOENT` and killing the
        // VM memory backend (board 15292, review 283 finding 1634).
        if self.regions[index].layout.is_unmapped(offset)
            || self.regions[index].disk().is_some_and(|disk| offset >= disk.size)
        {
            // A concurrent fault resolution may already have woken the waiter.
            let _ = self.uffd().wake(address, ps);
            return Ok(FaultOutcome::Resolved(Some(address..address + ps)));
        }
        if fault.wp {
            let unregistered = self.regions[index].layout.is_unregistered_zeros(offset);
            if unregistered {
                // Stale WP fault from a briefly WP-protected `Entry::Zeros` range that has since
                // been unregistered (e.g. skipped during reclaim): already woken.
                let _ = self.uffd().wake(address, ps);
                return Ok(FaultOutcome::Resolved(Some(address..address + ps)));
            }
            let (stale_reclaimed, disk_dirtied) = {
                let region = &mut self.regions[index];
                if let Some(disk) = region.disk_mut() {
                    let node = offset / node_bytes(&disk.blocks);
                    if disk.is_lazy(offset) {
                        (true, false)
                    } else {
                        disk.dirty.insert(offset);
                        let next_gen = disk.next_lru_gen();
                        disk.note_touched_node(node, next_gen);
                        disk.stats.wp_faults += 1;
                        crate::metrics::record_disk_wp_fault();
                        (false, true)
                    }
                } else {
                    (false, false)
                }
            };
            if stale_reclaimed {
                // Stale WP fault queued before an atomic reclaim replaced this node with
                // `Entry::Lazy`: wake the waiter so it retries on the new `Entry::Lazy` VMA
                // (`UFFD_MISSING`) rather than sleeping forever on `fault_wqh`.
                self.uffd().wake(address, ps).map_err(|err| {
                    Error::io(format!("waking stale wp fault at {address:#x}"), err)
                })?;
                return Ok(FaultOutcome::Resolved(Some(address..address + ps)));
            }
            // Invalidate the VQ fast path BEFORE unprotecting the newly WP-dirtied page so no
            // concurrent fast flush with an empty or disjoint run list can acknowledge without
            // draining `disk.dirty`.
            if disk_dirtied {
                self.disable_vq_fast_path(index);
            }
            self.uffd_writeprotect(address, ps, false, &format!("unprotecting {address:#x}"))?;
            return Ok(FaultOutcome::Resolved(None));
        }
        if !self.regions[index].is_window() && self.pull_ram(index, offset)? {
            return Ok(FaultOutcome::Resolved(Some(address..address + ps)));
        }
        if !self.regions[index].of_an_image() {
            // A window's: of a page a file entry maps, as its zeros and nothing fault nowhere.
            // One a change remapped since the fault finds its new mapping, woken.
            if allow_async {
                let wake = address..address + ps;
                if let Some(covered) = self.existing_cover_range(index, address) {
                    return Ok(FaultOutcome::Coalesced(covered));
                }
                let fetches = self.missing_piece_fetches(index, &[(offset, ps)]);
                if !fetches.is_empty() {
                    return self.admit_or_defer_bring_in(BringInRequest {
                        index,
                        installs: vec![(offset, ps)],
                        wake,
                        fetches,
                        admitted_at,
                        allow_defer: true,
                        leases: Vec::new(),
                    });
                }
                match self.try_install_all_or_requeue(
                    index,
                    vec![(offset, ps)],
                    wake,
                    admitted_at,
                    true,
                    Vec::new(),
                )? {
                    FaultOutcome::Resolved(_) => {}
                    other => return Ok(other),
                }
            } else {
                self.install_dontwake_wp(index, offset, ps, force_wp)?;
                self.install_around(index, offset)?;
            }
            self.uffd().wake(address, ps).map_err(|err| Error::io("waking a fault", err))?;
            return Ok(FaultOutcome::Resolved(Some(address..address + ps)));
        }
        let node = self.node_of(index, offset);
        let woken = if self.regions[index].nodes().is_some_and(|nodes| nodes.contains_key(&node)) {
            if allow_async && let Some(covered) = self.existing_cover_range(index, address) {
                return Ok(FaultOutcome::Coalesced(covered));
            }
            let has_piece = self.has_live_piece(index, offset);
            if has_piece {
                if allow_async {
                    let wake = address..address + ps;
                    let fetches = self.missing_piece_fetches(index, &[(offset, ps)]);
                    if !fetches.is_empty() {
                        return self.admit_or_defer_bring_in(BringInRequest {
                            index,
                            installs: vec![(offset, ps)],
                            wake,
                            fetches,
                            admitted_at,
                            allow_defer: true,
                            leases: Vec::new(),
                        });
                    }
                    match self.try_install_all_or_requeue(
                        index,
                        vec![(offset, ps)],
                        wake,
                        admitted_at,
                        true,
                        Vec::new(),
                    )? {
                        FaultOutcome::Resolved(_) => {}
                        other => return Ok(other),
                    }
                } else {
                    self.check_image_healthy(index, "installing image pages")?;
                    let stale = self.install_dontwake_wp_or_stale(index, offset, ps, force_wp)?;
                    if stale.is_some() {
                        // Board 15793: `piece.cached` was retired or concurrently freed while
                        // paging in; fall back to reading the authoritative page from
                        // `BlockDevice` via `UFFDIO_COPY`.
                        self.install_backing_page_sync(index, offset, force_wp)?;
                    } else {
                        self.check_image_healthy(index, "installing image pages")?;
                        self.install_around(index, offset)?;
                    }
                }
            } else if !self.regions[index].layout.is_unregistered_zeros(offset) {
                // Either the node was materialized directly into its `Entry::Lazy` anonymous VMA
                // (over-budget disk node or persist-time fault, review 281 finding 1611) and this
                // page was later discarded (`MADV_DONTNEED`), OR an already-mapped `Entry::File`
                // piece's extent was retired/freed by a later `BlockDevice` compaction and its
                // arena slab was evicted under host memory pressure (board 15793): copy the single
                // authoritative backing page rather than calling `map_node` over sibling
                // guest-written pages.
                if allow_async && !self.has_pending_disk_commits(index) {
                    return self.admit_or_defer_read_backing_page(
                        fault,
                        index,
                        offset,
                        address..address + ps,
                        admitted_at,
                    );
                }
                self.install_backing_page_sync(index, offset, force_wp)?;
            }
            address..address + ps
        } else if allow_async {
            if let Some(covered) = self.existing_cover_range(index, address) {
                return Ok(FaultOutcome::Coalesced(covered));
            }
            // Fast hot path: if every tree leaf, extent cache entry, and cache part covering this
            // node is already resident in memory, map, install, and wake synchronously in
            // microseconds. Otherwise prepare tree lookup, extent open, `place`, `bring_in` (and
            // over-budget materialization) completely off the `Vm::run` thread (board 15558,
            // review 380 finding 2297).
            match self.map_node_hot_or_async(fault, index, node, admitted_at, lookahead_observed)? {
                FaultOutcome::Resolved(Some(range)) => range,
                other => return Ok(other),
            }
        } else {
            self.map_node(index, node)?
        };
        let (start, len) = (woken.start, woken.end - woken.start);
        self.uffd().wake(start, len).map_err(|err| Error::io("waking faults", err))?;
        self.maybe_spawn_deferred_reclaim(index);
        Ok(FaultOutcome::Resolved(Some(woken)))
    }

    /// Installs the `len` bytes at region `index`'s `offset`, of the pieces mapped there: each
    /// page's part paged in, then the page installed from its arena if the part is where its
    /// entry maps it, else a copy of its bytes; under the part's lock, which an eviction takes, so
    /// that nothing moves it between the look and the install (spec_models::placed_parts,
    /// checkUnderLock). A disk's copies are installed write-protected: they hold its image's bytes,
    /// not the guest's writes, which the kernel tracks there (board 14870).
    #[cfg_attr(
        not(target_os = "linux"),
        allow(unused_variables, reason = "eager parts are paged in before send_map")
    )]
    pub(super) fn install(&mut self, index: usize, offset: u64, len: u64) -> Result<(), Error> {
        match &self.filling {
            #[cfg(target_os = "linux")]
            Filling::Faults(_) => self.install_with_wp(index, offset, len, false, false),
            #[cfg(target_os = "linux")]
            Filling::Closed => Err(Error::peer_gone("userfaultfd closed (VM gone)")),
            // Already paged in before `send_map` by `page_in_pieces`.
            Filling::Eager => Ok(()),
        }
    }

    /// Like [`Vm::install`], but uses `UFFDIO_CONTINUE_MODE_DONTWAKE` / `UFFDIO_COPY_MODE_DONTWAKE`
    /// so parked readers stay blocked until the caller finishes post-install health validation and
    /// explicitly invokes `uffd.wake(...)` (review 399 finding 2433).
    #[cfg_attr(
        not(target_os = "linux"),
        allow(unused_variables, reason = "eager parts are paged in before send_map")
    )]
    pub(super) fn install_dontwake(
        &mut self,
        index: usize,
        offset: u64,
        len: u64,
    ) -> Result<(), Error> {
        self.install_dontwake_wp(index, offset, len, false)
    }

    #[cfg_attr(
        not(target_os = "linux"),
        allow(unused_variables, reason = "eager parts are paged in before send_map")
    )]
    pub(super) fn install_dontwake_wp(
        &mut self,
        index: usize,
        offset: u64,
        len: u64,
        wp: bool,
    ) -> Result<(), Error> {
        match &self.filling {
            #[cfg(target_os = "linux")]
            Filling::Faults(_) => self.install_with_wp(index, offset, len, true, wp),
            #[cfg(target_os = "linux")]
            Filling::Closed => Err(Error::peer_gone("userfaultfd closed (VM gone)")),
            // Already paged in before `send_map` by `page_in_pieces`.
            Filling::Eager => Ok(()),
        }
    }

    /// Returns true if `offset` in region `index` is covered by a piece whose cached extent has
    /// not been retired by `OpenCell::free` (board 15793).
    #[cfg(target_os = "linux")]
    pub(super) fn has_live_piece(&self, index: usize, offset: u64) -> bool {
        self.regions[index].pieces.range(..=offset).next_back().is_some_and(
            |(&piece_off, piece)| offset < piece_off + piece.len && !piece.cached.is_retired(),
        )
    }

    /// Like [`Vm::install_dontwake_wp`], but on an already-mapped image node returns
    /// `Ok(Some((at, remaining_len)))` if a piece's cached extent is retired or `bring_in` fails
    /// with `Errno::ENOENT` so the caller can install the authoritative backing page from
    /// `BlockDevice` (board 15793).
    #[cfg(target_os = "linux")]
    pub(super) fn install_dontwake_wp_or_stale(
        &mut self,
        index: usize,
        offset: u64,
        len: u64,
        wp: bool,
    ) -> Result<Option<(u64, u64)>, Error> {
        let uffd = match &self.filling {
            Filling::Faults(uffd) => &**uffd,
            Filling::Closed => return Err(Error::peer_gone("userfaultfd closed (VM gone)")),
            // Already paged in before `send_map` by `page_in_pieces`.
            Filling::Eager => return Ok(None),
        };
        let daemon = self.tenant.daemon();
        let gone = &self.gone;
        let mut check_stop = || Self::check_uffd_retry_stop(daemon, gone);
        install_inner_on(
            &self.regions,
            &self.runtime,
            uffd,
            &mut self.window_dispatch.pending_faults,
            &mut check_stop,
            index,
            offset,
            len,
            InstallOptions {
                refetch: RefetchPolicy::SyncRefetch,
                wake: WakePolicy::DontWake,
                write_protect: wp,
                stale_fallback: true,
                ahead: false,
            },
        )
    }

    /// Synchronously reads one authoritative backing page at `offset` from region `index`'s
    /// `BlockDevice` (draining pending disk commits and overlaying `pending_discards`) and
    /// installs it via `UFFDIO_COPY_MODE_DONTWAKE` (optionally write-protected when `force_wp` is
    /// true). Used for both materialized anonymous nodes (review 281 finding 1611) and evicted
    /// pages whose `Entry::File` piece was retired/freed by `BlockDevice` compaction (board
    /// 15793).
    #[cfg(target_os = "linux")]
    pub(super) fn install_backing_page_sync(
        &mut self,
        index: usize,
        offset: u64,
        force_wp: bool,
    ) -> Result<(), Error> {
        let ps = page_size();
        let base = self.regions[index].described.base_host_virt_addr;
        let address = base + offset;
        // Drain only queued/in-flight entries (NOT `unflushed_group`) so a nested fault inside a
        // multi-chunk `commit_disk_at` cannot deadlock waiting for the suspended producer to
        // enqueue its final chunk (review 857 #5004). Any already-staged chunks are visible in
        // `blocks.read(...)` immediately after `BlockDevice::stage()`.
        if self.has_queued_or_inflight_disk_commits(index) {
            self.drain_disk_queued(index)?;
        }
        // Validate writeback/device/cell health AFTER `drain_disk` (which may harvest
        // `disk.failed` while returning `Ok(())`) and again around `copy_dontwake` before waking
        // the reader (review 398 findings 2430 & 2431).
        self.check_image_healthy(index, &format!("reading backing page at {offset:#x}"))?;
        let (blocks, from) = self.image_of(index);
        let mut page = vec![0u8; ps as usize];
        let read = blocks.read(from + offset, &mut page).map_err(|err| {
            Error::Storage(err.context(format!("reading backing page at {:#x}", from + offset)))
        })?;
        if read != ps as usize {
            return Err(Error::internal(format!(
                "short read ({read} of {ps}) for backing page at {:#x}",
                from + offset
            )));
        }
        if let Some(disk) = self.regions[index].disk() {
            zero_discarded_bytes(from + offset, &mut page, &disk.pending_discards);
        }
        bucket_cell::buggify::probe("fdisk_retired_piece_recovered");
        self.check_image_healthy(index, &format!("installing backing page at {offset:#x}"))?;
        self.uffd_copy(
            address,
            &page,
            uffd::Install { protected: force_wp, wake: false },
            &format!("installing backing page at {address:#x}"),
        )?;
        self.check_image_healthy(index, &format!("installing backing page at {offset:#x}"))?;
        Ok(())
    }

    /// Non-blocking variant of [`Vm::install_with_wp`]: installs all already-present pages in
    /// `offset..offset + len` and returns `Ok(None)` when the entire range was installed, or
    /// `Ok(Some((at, remaining_len)))` as soon as a page's part is missing/evicted so the caller
    /// can re-enqueue it asynchronously without calling `block_on(bring_in)` on `Vm::run` (review
    /// 380 finding 2298).
    #[cfg(target_os = "linux")]
    pub(super) fn try_install_present(
        &mut self,
        index: usize,
        offset: u64,
        len: u64,
    ) -> Result<Option<(u64, u64)>, Error> {
        self.install_present(index, offset, len, false)
    }

    /// Installs what of its part is in memory around region `index`'s page at `offset`, which a
    /// guest came back to and which is in, and wakes the faults there ([`around`]).
    ///
    /// Without it, VMs stop sharing what they come back to once the host took it from them: x86
    /// KVM hands a fault it can't resolve at once to a worker, which faults the page in for
    /// writing whatever the guest's access was (`async_pf_execute`; `cladefs_core::dax::uffd`).
    /// The mapping is private, so that the worker makes the VM a copy of its own of each page a
    /// guest faults on, and none of a page there before the guest's access (board 19891).
    ///
    /// Only what the page's own fault would install as it does: nothing while a reclaim or a
    /// collapse holds writes there back, which would miss those to a page installed unprotected,
    /// nor of guest memory still coming from the VM's last host.
    #[cfg(target_os = "linux")]
    pub(super) fn install_around(&mut self, index: usize, offset: u64) -> Result<(), Error> {
        let region = &self.regions[index];
        if self.incoming.is_some() && !region.is_window() {
            return Ok(());
        }
        let Some(range) = around(region, offset) else { return Ok(()) };
        let base = region.described.base_host_virt_addr;
        let (start, len) = (base + range.start, range.end - range.start);
        if self.writes_held_back(&(start..start + len)) {
            return Ok(());
        }
        // Evicted meanwhile, the rest waits for a fault of its own.
        self.install_present(index, range.start, len, true)?;
        self.check_image_healthy(index, "installing image pages")?;
        self.uffd().wake(start, len).map_err(|err| Error::io("waking faults", err))
    }

    /// [`Vm::try_install_present`], of pages a fault waits for or, `ahead`, that none does.
    #[cfg(target_os = "linux")]
    fn install_present(
        &mut self,
        index: usize,
        offset: u64,
        len: u64,
        ahead: bool,
    ) -> Result<Option<(u64, u64)>, Error> {
        let uffd = match &self.filling {
            Filling::Faults(uffd) => &**uffd,
            Filling::Closed => return Err(Error::peer_gone("userfaultfd closed (VM gone)")),
            // Already paged in before `send_map` by `page_in_pieces`.
            Filling::Eager => return Ok(None),
        };
        let daemon = self.tenant.daemon();
        let gone = &self.gone;
        let mut check_stop = || Self::check_uffd_retry_stop(daemon, gone);
        install_inner_on(
            &self.regions,
            &self.runtime,
            uffd,
            &mut self.window_dispatch.pending_faults,
            &mut check_stop,
            index,
            offset,
            len,
            InstallOptions {
                refetch: RefetchPolicy::PresentOnly,
                wake: WakePolicy::DontWake,
                write_protect: false,
                stale_fallback: false,
                ahead,
            },
        )
    }

    /// [`Vm::install`] / [`Vm::install_dontwake`]: fast-paths already-present runs and batches
    /// contiguous pages into one `UFFDIO_CONTINUE` ioctl per run, resuming from partial `EAGAIN`
    /// counts, draining pending events on zero-progress `EAGAIN`, and skipping already-present
    /// (`EEXIST`) pages rather than issuing one `block_on` and one ioctl per 4 KiB page
    /// (board 15486, review 399 finding 2433).
    #[cfg(target_os = "linux")]
    pub(super) fn install_with_wp(
        &mut self,
        index: usize,
        offset: u64,
        len: u64,
        dontwake: bool,
        wp: bool,
    ) -> Result<(), Error> {
        let uffd = match &self.filling {
            Filling::Faults(uffd) => &**uffd,
            Filling::Closed => return Err(Error::peer_gone("userfaultfd closed (VM gone)")),
            Filling::Eager => {
                return Err(Error::internal(
                    "install_with_wp called on eager VM without userfaultfd",
                ));
            }
        };
        let daemon = self.tenant.daemon();
        let gone = &self.gone;
        let mut check_stop = || Self::check_uffd_retry_stop(daemon, gone);
        let missing = install_inner_on(
            &self.regions,
            &self.runtime,
            uffd,
            &mut self.window_dispatch.pending_faults,
            &mut check_stop,
            index,
            offset,
            len,
            InstallOptions {
                refetch: RefetchPolicy::SyncRefetch,
                wake: if dontwake { WakePolicy::DontWake } else { WakePolicy::Wake },
                write_protect: wp,
                stale_fallback: false,
                ahead: false,
            },
        )?;
        debug_assert!(missing.is_none());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn install_inner(
        &self,
        uffd: &dyn Userfaultfd,
        pending_faults: &mut std::collections::VecDeque<Fault>,
        index: usize,
        offset: u64,
        len: u64,
        opts: InstallOptions,
    ) -> Result<Option<(u64, u64)>, Error> {
        let daemon = self.tenant.daemon();
        let gone = &self.gone;
        let mut check_stop = || Self::check_uffd_retry_stop(daemon, gone);
        install_inner_on(
            &self.regions,
            &self.runtime,
            uffd,
            pending_faults,
            &mut check_stop,
            index,
            offset,
            len,
            opts,
        )
    }
}

/// The least [`around`] a page: Linux's own faults on a file map as much around theirs
/// (`fault_around_bytes`).
#[cfg(target_os = "linux")]
const AROUND: u64 = 64 << 10;

/// What to install with `region`'s page at `offset`: of the part the page is of, as far as the
/// region maps it on from there, the largest aligned block all in memory, or [`AROUND`] if that is
/// larger, which brings back from swap what it holds. None if the page isn't in memory, or not
/// where the region maps it: installing what is elsewhere would copy it.
#[cfg(target_os = "linux")]
fn around(region: &Region, offset: u64) -> Option<Range<u64>> {
    let ps = page_size();
    let (&start, piece) = region.pieces.range(..=offset).next_back()?;
    // A retired extent's pages are read from the image anew ([`Vm::install_backing_page_sync`]).
    if offset >= start + piece.len || piece.cached.is_retired() {
        return None;
    }
    let page = (offset - start) / ps;
    let mut part = None;
    piece.cached.each_present(piece.page..piece.page + piece.len / ps, &mut |present| {
        let first = present.page - piece.page;
        let home = PhysLocation { arena: piece.at.arena, offset: piece.at.offset + first * ps };
        if let Some(slab) = present.slab
            && (first..first + present.count).contains(&page)
            && present.at == home
        {
            let (arena, ..) = slab.residency_handle();
            part = Some((first, present.count, arena));
        }
    });
    let (first, count, arena) = part?;
    let mut size = count.next_power_of_two();
    loop {
        let from = (page - first) & !(size - 1);
        let block = first + from..first + (from + size).min(count);
        let (at, len) = (piece.at.offset + block.start * ps, (block.end - block.start) * ps);
        // Asked outside the part's lock: a part evicted since installs nothing.
        let in_memory = || {
            cladefs_core::slabs::cachestat_range(&arena, at, len)
                .is_some_and(|pages| pages.evicted_pages == 0)
        };
        if size * ps <= AROUND || in_memory() {
            return Some(start + block.start * ps..start + block.end * ps);
        }
        size /= 2;
    }
}

#[cfg(target_os = "linux")]
#[allow(
    clippy::too_many_arguments,
    reason = "internal helper takes explicit parameters without an extra wrapper struct"
)]
pub(super) fn install_inner_on(
    regions: &[Region],
    runtime: &tokio::runtime::Handle,
    uffd: &dyn Userfaultfd,
    pending_faults: &mut std::collections::VecDeque<Fault>,
    check_stop: &mut dyn FnMut() -> Result<(), Error>,
    index: usize,
    offset: u64,
    len: u64,
    opts: InstallOptions,
) -> Result<Option<(u64, u64)>, Error> {
    enum Step {
        Advance(u64),
        Exists(u64),
        RetryAfterEvents,
        RetrySinglePage,
        GiveUp,
    }

    let allow_sync_refetch = matches!(opts.refetch, RefetchPolicy::SyncRefetch);
    let dontwake = matches!(opts.wake, WakePolicy::DontWake);
    let wp = opts.write_protect;
    let allow_stale_fallback = opts.stale_fallback;
    let ps = page_size();
    let region = &regions[index];
    let base = region.described.base_host_virt_addr;
    let install = uffd::Install { protected: wp, wake: !dontwake };
    let mut at = offset;
    while at < offset + len {
        let Some((&piece_offset, piece)) = region.pieces.range(..=at).next_back() else {
            at += ps;
            continue;
        };
        if at >= piece_offset + piece.len {
            at += ps;
            continue;
        }
        let end = (offset + len).min(piece_offset + piece.len);
        // COPY/CONTINUE never overwrite present pages (EEXIST). A live file
        // piece must nevertheless never point into a zero or lazy mapping.
        if let Some(disk) = region.disk()
            && (ranges_overlap(&disk.lazy_ranges, at..end)
                || !region.layout.unregistered_zeros_in(at..end).is_empty())
        {
            return Err(Error::conflict(disk.monitor.conflict(
                disk.id,
                format!(
                    "install over lazy/zero mapping offset={at:#x} end={end:#x} wp={wp} gen={}",
                    disk.lru_gen
                ),
            )));
        }
        let pages_left = (end - at) / ps;
        let page = piece.page + (at - piece_offset) / ps;
        let expected =
            PhysLocation { arena: piece.at.arena, offset: piece.at.offset + (at - piece_offset) };
        let mut zero_progress_retries = 0u32;
        let mut single_page = false;
        let deadline = Instant::now() + ANSWER;
        let advanced = loop {
            let mut step: Option<Result<Step, std::io::Error>> = None;
            piece.cached.each_present(page..page + pages_left, &mut |present| {
                if step.is_some() || present.page != page {
                    return;
                }
                let address = base + at;
                let run_pages = if single_page { 1 } else { present.count.min(pages_left) };
                let run_bytes = run_pages * ps;
                step = Some(
                    if let Some(slab) = present.slab
                        && present.at == expected
                    {
                        // In the VM's page tables from now on: punched as it is freed.
                        slab.list();
                        match uffd.continue_once(address, run_bytes, install) {
                            Ok(uffd::FillOutcome::Done) => Ok(Step::Advance(run_bytes)),
                            Ok(uffd::FillOutcome::Again { copied }) if copied > 0 => {
                                if copied > run_bytes || !copied.is_multiple_of(ps) {
                                    Err(std::io::Error::other(format!(
                                        "invalid partial continue count {copied} of {run_bytes}"
                                    )))
                                } else {
                                    Ok(Step::Advance(copied))
                                }
                            }
                            Ok(uffd::FillOutcome::Again { .. }) if opts.ahead => Ok(Step::GiveUp),
                            Ok(uffd::FillOutcome::Again { .. }) => Ok(Step::RetryAfterEvents),
                            Ok(uffd::FillOutcome::Exists) => Ok(Step::Exists(address)),
                            Err(err)
                                if err.raw_os_error() == Some(libc::ENOENT) && run_bytes > ps =>
                            {
                                Ok(Step::RetrySinglePage)
                            }
                            Err(err) if err.raw_os_error() == Some(libc::ENOENT) && opts.ahead => {
                                Ok(Step::Advance(ps))
                            }
                            // No memory to bring the page back from swap: `ENOMEM`, which Linux 7
                            // reports as `EFAULT`. The page is there, as the slab is held here.
                            Err(err)
                                if matches!(
                                    err.raw_os_error(),
                                    Some(libc::ENOMEM | libc::EFAULT)
                                ) && opts.ahead =>
                            {
                                Ok(Step::GiveUp)
                            }
                            Err(err) => Err(err),
                        }
                    } else if opts.ahead {
                        Ok(Step::GiveUp)
                    } else {
                        let mut bytes = vec![0; ps as usize];
                        present
                            .slab
                            .map_or(Err(std::io::ErrorKind::NotFound.into()), |slab| {
                                slab.read(present.at.offset - slab.location().offset, &mut bytes)
                            })
                            .and_then(|()| {
                                uffd.copy_once(address, &bytes, install).and_then(|outcome| {
                                    match outcome {
                                        uffd::FillOutcome::Done => Ok(Step::Advance(ps)),
                                        uffd::FillOutcome::Again { copied } if copied > 0 => {
                                            if copied > ps || !copied.is_multiple_of(ps) {
                                                Err(std::io::Error::other(format!(
                                                    "invalid partial copy count {copied} of {ps}"
                                                )))
                                            } else {
                                                Ok(Step::Advance(copied))
                                            }
                                        }
                                        uffd::FillOutcome::Again { .. } => {
                                            Ok(Step::RetryAfterEvents)
                                        }
                                        uffd::FillOutcome::Exists => Ok(Step::Exists(address)),
                                    }
                                })
                            })
                    },
                );
            });
            match step {
                Some(Ok(Step::Advance(bytes))) => break bytes,
                Some(Ok(Step::Exists(addr))) => {
                    if !dontwake {
                        uffd.wake(addr, ps)
                            .map_err(|err| Error::io(format!("waking {addr:#x}"), err))?;
                    }
                    break ps;
                }
                Some(Ok(Step::RetryAfterEvents)) => {
                    // Cache part lock has been released by `each_present`; drain pending uffd
                    // events (preserving faults in `pending_faults`) before retrying.
                    let mut ops = uffd::Ops::new(uffd, pending_faults, deadline, check_stop);
                    ops.wait_for_eagain_clear(&mut zero_progress_retries)?;
                }
                Some(Ok(Step::RetrySinglePage)) => {
                    single_page = true;
                }
                Some(Ok(Step::GiveUp)) => return Ok(None),
                Some(Err(err)) => {
                    return Err(Error::io(format!("installing {:#x}", base + at), err));
                }
                // Not yet present or evicted before the look: return remaining range when
                // non-blocking (review 380 finding 2298), or page in synchronously on barrier
                // / prefault paths.
                None => {
                    if !allow_sync_refetch {
                        return Ok(Some((at, (offset + len) - at)));
                    }
                    if allow_stale_fallback && piece.cached.is_retired() {
                        return Ok(Some((at, (offset + len) - at)));
                    }
                    // cladefs: outside the simulation: a VM memory thread blocks on the
                    // runtime.
                    match runtime.block_on(piece.cached.clone().bring_in(page)) {
                        Ok(_) => {}
                        Err(Errno::ENOENT) if allow_stale_fallback => {
                            return Ok(Some((at, (offset + len) - at)));
                        }
                        Err(errno) => return Err(Error::cell("paging in", errno)),
                    }
                }
            }
        };
        at += advanced;
    }
    Ok(None)
}
