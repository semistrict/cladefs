// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a daemon started afresh on a copy of a host's disk and bucket (a shadow) computes, held
//! against what the live daemon holds (board 15001, doc-24's "Reopening anywhere"): the comparison
//! shared by `madsim/reopen.rs`, whose docs say what is compared and what is left out, and
//! `Op::CheckReopenEquivalence`.

use super::cluster::{Cluster, ClusterState, HostSeat, boot_cluster_host};
use super::config::{BucketFaultLevel, ClusterConfig};
use super::coverage_guards::SimCellKind;
use super::executor::{ExecCtx, connect_guest_of, open_cell_of};
use super::model::is_loss_error;
use super::observer::Outcome;
use bucket_cell::cell::Kind;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::Daemon;
use cladefs::cladefsd::held::{Cell, HeadKek, Held};
use cladefs_core::{CellId, Errno, ExtentId};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How long a shadow may take to boot, and to open a cell, in the simulation's time: a boot in the
/// world takes well under a second.
pub const SHADOW_WITHIN: Duration = Duration::from_secs(60);

/// What the workload knows of a cell it has open, as a check compares it: whether its state is
/// decided (its last commit told done at rest, with nothing written, freed or failed since), and
/// whether the cell itself is durable, which a fresh daemon drops if not.
#[derive(Clone, Copy, Debug)]
pub struct Decided {
    pub state: bool,
    pub cell: bool,
}

/// Where a host keeps what the comparison tells apart.
#[derive(Clone, Debug)]
pub struct Disks {
    /// Each disk's root: its cells are in `cells`, its POSIX WAL in `wal`.
    pub roots: Vec<PathBuf>,
    /// The part cache's directory on each disk, in its shards' order.
    pub part_cache: Vec<PathBuf>,
    /// Whether a cell may be being handed over as they are compared, or what a hand-over that failed
    /// left cleared later: a copy it brought is then no finding yet. Whoever says so checks that none
    /// stays ([`left_over`]).
    pub still_moving: bool,
}

/// The directories on a disk listed as `disk` that a hand-over brought, and that are not known to be
/// their cells yet, relative to its root (excluding `.removing-*` directories already moved out of
/// the cell namespace for local-only removal).
fn staged(disk: &BTreeMap<PathBuf, host_fs::mem::Stat>) -> Vec<&Path> {
    marked(disk, cladefs_core::cell_dir::STAGED)
        .into_iter()
        .filter(|dir| super::cluster::removing_cell_named(dir).is_none())
        .collect()
}

/// The directories on `disk` that hold a file named `marker`.
fn marked<'a>(disk: &'a BTreeMap<PathBuf, host_fs::mem::Stat>, marker: &str) -> Vec<&'a Path> {
    (disk.keys())
        .filter(|path| path.file_name().is_some_and(|name| name == marker))
        .filter_map(|path| path.parent())
        .collect()
}

/// What makings, removals and hand-overs that failed left on the disks of the host of `node`, for
/// nobody.
pub async fn left_over(node: &madsim::runtime::NodeHandle) -> Result<Vec<String>, String> {
    left_over_except(node, &BTreeMap::new(), 0).await.map(|(left, _)| left)
}

/// Like [`left_over`], exempting ONLY genuinely still-pending `staged` offers matching
/// `copies::fate`'s `Fate::Wait` predicate (`said.swaps.is_some_and(|s| head_swaps <= s)` and
/// `said.target == 0 || said.target == host_boot_id`) for lost-disk persistent cells in
/// `pending_heads` (pre-copy markers without `swaps` and obsolete offers are never exempted).
/// Returns `(unexempted_leftovers, had_exempted_pending_staged)` so callers can preserve any host
/// carrying a pending staged copy until after `verify_surviving_cell` takes the cell (review
/// #2118 #8485).
pub async fn left_over_except(
    node: &madsim::runtime::NodeHandle,
    pending_heads: &BTreeMap<CellId, u64>,
    host_boot_id: u64,
) -> Result<(Vec<String>, bool), String> {
    let disk = host_fs::walk_disk(node.id());
    let staged_dirs: Vec<PathBuf> = staged(&disk).into_iter().map(Path::to_owned).collect();
    let mut brought = Vec::new();
    let mut had_exempted = false;
    for dir in staged_dirs {
        let pending_swaps =
            super::cluster::cell_named(&dir).and_then(|cell| pending_heads.get(&cell).copied());
        let exempted = if let Some(head_swaps) = pending_swaps {
            let abs = Path::new("/").join(&dir);
            let said = node
                .spawn(async move {
                    cladefs_core::cell_dir::HandOver::of(&abs, cladefs_core::cell_dir::STAGED).await
                })
                .await
                .map_err(|err| format!("reading staged marker for {}: {err}", dir.display()))?;
            matches!(
                said,
                Ok(Some(said))
                    if said.swaps.is_some_and(|swaps| head_swaps <= swaps)
                        && (said.target == 0 || said.target == host_boot_id)
            )
        } else {
            false
        };
        if exempted {
            had_exempted = true;
        } else {
            brought.push(format!("/{}, staged", dir.display()));
        }
    }
    let half = super::cluster::cells_half_removed(node.id())
        .into_iter()
        .map(|cell| format!("cell {cell}: half removed"));
    Ok((
        unmade_for_nobody(node).await?.into_iter().chain(brought).chain(half).collect(),
        had_exempted,
    ))
}

/// A daemon booted on a copy of a live host's disk and bucket.
pub struct Shadow {
    pub node: madsim::runtime::NodeHandle,
    pub daemon: Arc<Daemon>,
    /// Its disk as the live daemon left it, before its boot.
    pub before: BTreeMap<PathBuf, host_fs::mem::Stat>,
    /// The placement token of the host it shadows.
    pub token: u64,
}

impl Shadow {
    /// What differs between `held`, the live daemon's, and what this one computes. `decided` says
    /// what the workload knows of each cell it has open.
    pub async fn compared(
        &self,
        held: &Held,
        decided: &BTreeMap<CellId, Decided>,
        disks: &Disks,
        unpolled_shred_ok: &BTreeSet<CellId>,
    ) -> Result<Vec<String>, String> {
        let Shadow { node: shadow, daemon, before, token } = self;
        // Its files on disk as its boot left them, before opening cells reads into the small cache and
        // evicts valid cached objects.
        let after_boot = host_fs::walk_disk(shadow.id());
        // Keep the shadow's new guests alive until we read its state.
        let cells: Vec<(CellId, Option<Kind>)> = (held.cells.iter())
            .map(|(&cell, live)| (cell, live.kind))
            .chain(held.failed.keys().map(|&cell| (cell, None)))
            .collect();
        let opening = daemon.clone();
        let mut found = Vec::new();
        let opened = shadow
            .spawn(async move {
                let mut opened = Vec::new();
                for (cell, kind) in cells {
                    let guest = match connect_guest_of(&opening, cell.tenant).await {
                        Ok(guest) => guest,
                        Err(errno) => {
                            opened.push((cell, Err(errno), None));
                            continue;
                        }
                    };
                    let kind = match kind {
                        Some(Kind::Sqlite) => SimCellKind::Sqlite,
                        Some(Kind::Memory) => SimCellKind::Memory,
                        // One of no kind, made before cells had kinds, is any.
                        Some(Kind::Disk) | None => SimCellKind::Disk,
                    };
                    let open = open_cell_of(&guest, cell, kind);
                    let open = madsim::time::timeout(SHADOW_WITHIN, open).await;
                    let open = open.unwrap_or(Err(Errno::ETIMEDOUT));
                    opened.push((cell, open, Some(guest)));
                }
                opened
            })
            .await
            .map_err(|err| format!("the shadow's openings: {err}"))?;
        let reopened = daemon.held();
        // A cell the shadow opened that failed there, refusing all: as a cell it can't open.
        for (cell, why) in &reopened.failed {
            found.push(format!("cell {cell}, opened on a fresh daemon, failed there: {why}"));
        }
        let after = host_fs::walk_disk(shadow.id());
        for (cell, open, _) in &opened {
            let known = decided.get(cell);
            // A cell not durable yet is a fresh daemon's to drop (`ENOENT`, board 7420): one the
            // workload has open says whether it is; one it closed, its close settling it, may not be
            // yet. Not a local fork whose head its making created, being made still, of the host's
            // placement: its directory and its head hold all its making goes on from, which a fresh
            // daemon's opening finishes (board 17659); refused, it is stranded, its head and
            // reference kept for good.
            if let (Err(Errno::ENOENT), None | Some(Decided { cell: false, .. })) = (open, known) {
                let (checking, id, token) = (daemon.clone(), *cell, *token);
                let being_made = async move { checking.head_being_made(id, token).await };
                match shadow.spawn(being_made).await {
                Ok(Ok(false)) => continue,
                Ok(Ok(true)) => found.push(format!(
                    "cell {cell}, a fork whose head is being made, did not open on a fresh daemon \
                     (ENOENT): its making stranded"
                )),
                Ok(Err(why)) => found.push(format!("cell {cell}'s head, on a fresh daemon: {why}")),
                Err(err) => found.push(format!("cell {cell}'s head, on a fresh daemon: {err}")),
            }
                continue;
            }
            // Only excuse `EROFS` when the snapshot bucket head itself proves the cell was ended
            // (`head.deleted()`, e.g. a local fork given up before landing or a closed cell deleted
            // since) and either it was not a live durable cell or the live uploader already observed
            // `EROFS` (board 16816, review 949 #5464). For `ESTALE`, require the live uploader to
            // agree. Never excuse `EIO` or unproven `EROFS` on a live head (review 947 #5457).
            if let Err(Errno::EROFS) = open {
                let live_erofs =
                    held.cells.get(cell).and_then(|c| c.upload_failed) == Some(Errno::EROFS);
                let may_be_ended =
                    live_erofs || matches!(known, None | Some(Decided { cell: false, .. }));
                if may_be_ended {
                    let (checking, id) = (daemon.clone(), *cell);
                    let deleted =
                        shadow.spawn(async move { checking.head_deleted(id).await }).await;
                    if matches!(deleted, Ok(Ok(true))) {
                        continue;
                    }
                }
            }
            if let Err(Errno::ESTALE) = open
                && held.cells.get(cell).and_then(|c| c.upload_failed) == Some(Errno::ESTALE)
            {
                continue;
            }
            // Only excuse `EACCES` when the snapshot bucket head itself proves the cell is
            // permanently shredded (`head.shredded == true`). When the live daemon's KMS already
            // knows the cell is shredded (`held.shredded_cells.contains(cell)`), require the live
            // writer to have halted into `held.failed` (never still serving healthy in
            // `held.cells`); consult `unpolled_shred_ok` only when the live KMS has not observed
            // the shred yet. Never excuse `EACCES` on an unshredded cell.
            if let Err(Errno::EACCES) = open {
                let shred_excused = if held.shredded_cells.contains(cell) {
                    !held.cells.contains_key(cell) && held.failed.contains_key(cell)
                } else {
                    unpolled_shred_ok.contains(cell)
                };
                if shred_excused {
                    let (checking, id) = (daemon.clone(), *cell);
                    let shredded =
                        shadow.spawn(async move { checking.head_shredded(id).await }).await;
                    if matches!(shredded, Ok(Ok(true))) {
                        continue;
                    }
                }
            }
            if let Err(errno) = open {
                let decided = match known {
                    Some(Decided { state: true, .. }) => "decided",
                    Some(Decided { state: false, .. }) => "undecided",
                    None => "not the workload's",
                };
                let here = match held.cells.get(cell) {
                    Some(live) => {
                        format!("at commit {}, {} extents", live.last_commit, live.extents.len())
                    }
                    None => format!("failed: {}", held.failed[cell]),
                };
                found.push(format!(
                "cell {cell}, open here ({decided}, {here}), opens not on a fresh daemon: {errno:?}"
            ));
            }
        }
        found.extend(compare_cells(held, &reopened, decided));
        found.extend(compare_caches(held, &reopened));
        found.extend(compare_keks(shadow, daemon, held, unpolled_shred_ok).await);
        found.extend(thrown_away(held, &reopened, before, &after_boot, &after, disks));
        found.extend(kept_for_nobody(shadow).await?);
        drop(opened);
        Ok(found)
    }
}

/// The cell directories on the disks of `node`'s host that a crash or a failure cut the making of
/// short, and no caller will ask for: those whose description doesn't name their cell, and the
/// ephemeral, whose IDs their calls minted.
async fn unmade_for_nobody(node: &madsim::runtime::NodeHandle) -> Result<Vec<String>, String> {
    let disk = host_fs::walk_disk(node.id());
    let unmade: Vec<PathBuf> =
        marked(&disk, local_cell::UNMADE).into_iter().map(Path::to_owned).collect();
    let reading = node.spawn(host_fs::blocking_async(move || {
        unmade
            .into_iter()
            .filter_map(|dir| {
                match local_cell::unmade_description_host(&Path::new("/").join(&dir)) {
                    Ok(local_cell::UnmadeDescription::Whole(cell)) if !cell.ephemeral => None,
                    described => Some(format!("/{}, unmade, {described:?}", dir.display())),
                }
            })
            .collect::<Vec<_>>()
    }));
    reading.await.map_err(|err| format!("reading unmade cells: {err}"))
}

/// Those of [`unmade_for_nobody`] and half-removed directories that `shadow`'s boot doesn't clear
/// in good time (boards 19787, 19989).
async fn kept_for_nobody(shadow: &madsim::runtime::NodeHandle) -> Result<Vec<String>, String> {
    let looking = madsim::time::Instant::now();
    loop {
        let kept = unmade_for_nobody(shadow).await?;
        let removed = super::cluster::cells_half_removed(shadow.id());
        if (kept.is_empty() && removed.is_empty()) || looking.elapsed() > SHADOW_WITHIN {
            let said = |dir| format!("{dir}: for nobody, and kept by a fresh daemon");
            let half = |cell| format!("cell {cell}: half removed, and kept so by a fresh daemon");
            return Ok(kept.into_iter().map(said).chain(removed.into_iter().map(half)).collect());
        }
        madsim::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The address of the shadow of check `number`: each its own, a node's address never taken again
/// after it is killed.
pub fn shadow_ip(number: usize) -> IpAddr {
    let (high, low) = (number / 250, number % 250);
    IpAddr::V4(Ipv4Addr::new(10, 1, u8::try_from(high).unwrap(), u8::try_from(low + 1).unwrap()))
}

impl Disks {
    /// Those of a cluster's host at `root`.
    fn of(root: &Path, config: &ClusterConfig) -> Self {
        let roots: Vec<PathBuf> = match config.extra_rw_disks {
            0 => std::iter::once(root.to_path_buf())
                .chain((1..=config.more_cache_shards).map(|s| root.join(format!("cache{s}"))))
                .collect(),
            extra => (0..=extra).map(|disk| root.join(format!("disk{disk}"))).collect(),
        };
        let part_cache = match config.nvme_part_cache {
            true => vec![root.join("nvme-part-cache")],
            false => roots.iter().map(|disk| disk.join("part-cache")).collect(),
        };
        // `heal.rs` checks that none stays.
        Self { roots, part_cache, still_moving: true }
    }
}

impl ExecCtx {
    /// Holds what host `h`'s daemon holds against a shadow booted on a copy of its disk and of the
    /// bucket, taken at one instant ([`Shadow::compared`]). The shadow has a bucket of its own that
    /// fails nothing, and reaches no host: it takes heads and tokens as `h` restarted would, which
    /// must fence nobody of the live cluster.
    pub(super) async fn check_reopened(&mut self, h: u8) -> Outcome {
        let node = self.cluster.host_node(h);
        let Some(live) = self.cluster.state.daemon(h).filter(|daemon| daemon.serving()) else {
            return Outcome::Skipped;
        };
        // One instant, nothing awaited: what the live daemon holds, its bucket's objects, its disk.
        let mut held = live.held();
        let objects = self.cluster.copy_objects();
        let (seat, state) = (HostSeat::shadow(h, shadow_ip(self.reopened)), Arc::default());
        self.reopened += 1;
        let ObjectsCopy { bucket, writing } = objects;
        let config = ClusterConfig {
            initial_bucket_faults: BucketFaultLevel::Healthy,
            ..self.cluster.config
        };
        let root = self.cluster.host_roots[usize::from(h - 1)].clone();
        let shadow = {
            let (seat, root, bucket) = (seat.clone(), root.clone(), bucket.clone());
            let state: Arc<ClusterState> = Arc::clone(&state);
            let ip = seat.ip;
            node_local::build_node(
                |b| b.name(format!("shadow of host{h}")).ip(ip),
                move || {
                    let (seat, root) = (seat.clone(), root.clone());
                    let (bucket, state) = (bucket.clone(), state.clone());
                    async move { boot_cluster_host(seat, &root, bucket, config, state).await }
                },
            )
        };
        host_fs::copy_disk(node, shadow.id());
        let before = host_fs::walk_disk(shadow.id());
        let cut: Vec<_> = (self.cluster.all_reachable_nodes().into_iter())
            .map(|other| self.cluster.cuts.both_ways(shadow.id(), other))
            .collect();
        // Its disk fails nothing: what it finds is the live one's state, not the faults'.
        host_fs::faults::set(host_fs::faults::Odds::NONE);
        writing.await;

        // Its cells fail by the faults about it, never by what it lost.
        let lost: Vec<_> = held.failed.iter().filter(|(_, why)| is_loss_error(why)).collect();
        assert!(lost.is_empty(), "host {h} lost what its cells held: {lost:?}");

        let left_out = self.not_reopened(h, &bucket, &held).await;
        held.cells.retain(|cell, _| !left_out.contains(cell));
        held.failed.retain(|cell, _| !left_out.contains(cell));
        let decided = self.decided_on(h);
        let unpolled_shred_ok = self.unpolled_shred_ok_on(h);
        let compared = match served(|| state.daemon(h), SHADOW_WITHIN).await {
            Ok(daemon) => {
                let shadow = Shadow { node: shadow.clone(), daemon, before, token: u64::from(h) };
                shadow
                    .compared(&held, &decided, &Disks::of(&root, &config), &unpolled_shred_ok)
                    .await
            }
            Err(err) => Err(format!("the shadow: {err}")),
        };
        // Nothing else starts the shadow again: down, as its kill leaves it.
        assert!(node_local::kill(shadow.id()).await, "the shadow started again as it was killed");
        host_fs::lose(shadow.id());
        state.forget(h);
        drop(cut);
        if self.disk_faults_on {
            host_fs::faults::set(super::cluster::SCHEDULE_DISK_FAULTS);
        }

        let found = compared.unwrap_or_else(|failed| vec![failed]);
        assert!(found.is_empty(), "host {h}, started afresh, computes otherwise: {found:#?}");
        // Counted by what was held against the shadow: a host with nothing open proves little.
        if held.cells.keys().any(|cell| decided.get(cell).is_some_and(|known| known.state)) {
            self.observer().milestone("reopen_equivalence_checked");
        } else {
            self.observer().milestone("reopen_nothing_decided");
        }
        Outcome::Done
    }

    /// The cells host `h` has open that its shadow, cut off from every host, can't open as it would:
    /// one whose head names a Peer WAL its recovery asks, one moving between hosts, and one another
    /// host may have taken, which `h` learns only as it next writes the head.
    async fn not_reopened(
        &mut self,
        h: u8,
        bucket: &ObjectBucket,
        held: &Held,
    ) -> BTreeSet<CellId> {
        let mut left_out = BTreeSet::new();
        for &cell in held.cells.keys().chain(held.failed.keys()) {
            let known = self.model.cells.iter().find(|known| known.cell == cell.id);
            let elsewhere = known.is_none_or(|known| {
                known.owner != h || !known.surely_its_owners() || known.maybe_deleted
            });
            let id = bucket_cell::layout::CellId { tenant: cell.tenant, id: cell.id };
            let head = bucket_cell::head::get(bucket, id).await.expect("a copied bucket reads");
            if elsewhere {
                self.observer().milestone("reopen_left_out_unsure_owner");
            } else if head.as_ref().is_some_and(|head| head.ephemeral_owner.is_some()) {
                // Ephemeral cells are bound to the live daemon's per-boot ID and do not reopen on
                // a fresh shadow daemon with a new boot ID.
            } else if head.is_some_and(|head| head.wal_peer.is_some()) {
                self.observer().milestone("reopen_left_out_peer_wal");
            } else {
                continue;
            }
            left_out.insert(cell);
        }
        left_out
    }

    /// What the model knows of the cells host `h` owns.
    fn decided_on(&self, h: u8) -> BTreeMap<CellId, Decided> {
        let owned = self.model.cells.iter().filter(|c| c.owner == h && !c.needs_reopen);
        let decided = owned.map(|cell| {
            let id = CellId { tenant: cell.tenant, id: cell.cell };
            (id, Decided { state: cell.at_rest, cell: cell.told_durable() })
        });
        decided.collect()
    }

    /// Cells whose `CellShredded` event host `h` may legitimately not have observed yet:
    /// - During the faulted workload: any cell shredded (or possibly shredded) on another host
    ///   (never one acknowledged on `h` itself, where `forget_on` runs synchronously).
    /// - After healing (`self.healed`): never any published shred (`c.shredded`), only cells whose
    ///   `ShredCell` failed before `events::publish` was confirmed (`c.shred_unsure`).
    fn unpolled_shred_ok_on(&self, h: u8) -> BTreeSet<CellId> {
        self.model
            .cells
            .iter()
            .filter(|c| {
                if self.healed {
                    c.shred_unsure && !c.shredded
                } else {
                    (c.shredded || c.shred_unsure || c.ending == Some(super::model::Ending::Shred))
                        && c.shredded_by != Some(h)
                }
            })
            .map(|c| CellId { tenant: c.tenant, id: c.cell })
            .collect()
    }
}

/// A copy of the bucket's objects at one instant, in a bucket of its own that fails nothing.
pub(super) struct ObjectsCopy {
    pub(super) bucket: Arc<ObjectBucket>,
    /// What puts them there, done before the copy is read.
    pub(super) writing: futures::future::BoxFuture<'static, ()>,
}

impl Cluster {
    /// The bucket's objects as they landed, now, behind its faults.
    pub(super) fn copy_objects(&self) -> ObjectsCopy {
        use futures::FutureExt as _;
        use object_store::ObjectStoreExt as _;
        let (objects, writing) = match (&self.objects, &self.gcs_server) {
            (Some(objects), _) => (Arc::new(objects.fork()), async {}.boxed()),
            (None, Some(server)) => {
                let landed = server.objects("cells");
                let copy = Arc::new(object_store::memory::InMemory::new());
                let to = copy.clone();
                let writing = async move {
                    for (key, bytes) in landed {
                        let put = to.put(&object_store::path::Path::from(key), bytes.into()).await;
                        put.expect("an in-memory bucket takes every object");
                    }
                };
                (copy, writing.boxed())
            }
            (None, None) => unreachable!("a cluster's bucket is in memory or a GCS server's"),
        };
        ObjectsCopy { bucket: Arc::new(ObjectBucket::new(objects, "")), writing }
    }
}

/// The daemon `registered` gives, once it serves, within `within`.
pub async fn served(
    registered: impl Fn() -> Option<Arc<Daemon>>,
    within: Duration,
) -> Result<Arc<Daemon>, String> {
    let booting = madsim::time::Instant::now();
    while booting.elapsed() < within {
        if let Some(daemon) = registered().filter(|daemon| daemon.serving()) {
            return Ok(daemon);
        }
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
    Err(format!("its daemon served not within {within:?}"))
}

/// What differs of the cells open (the module's docs).
fn compare_cells(live: &Held, shadow: &Held, decided: &BTreeMap<CellId, Decided>) -> Vec<String> {
    let mut found = Vec::new();
    for (cell, held) in &live.cells {
        let Some(again) = shadow.cells.get(cell) else { continue };
        let mut differ = |what: &str, live: String, fresh: String| {
            if live != fresh {
                found.push(format!("cell {cell}'s {what}: {live} here, {fresh} on a fresh daemon"));
            }
        };
        differ("kind", format!("{:?}", held.kind), format!("{:?}", again.kind));
        differ("capacity", held.capacity.to_string(), again.capacity.to_string());
        // The workload's own cells say whether they are decided; any other a writer has open, the
        // workload knows nothing of.
        if !decided.get(cell).is_some_and(|decided| decided.state) {
            continue;
        }
        differ("last commit", held.last_commit.to_string(), again.last_commit.to_string());
        differ("own bytes", held.own.to_string(), again.own.to_string());
        differ("inherited bytes", held.inherited.to_string(), again.inherited.to_string());
        differ("extents", extents(held), extents(again));
        if let (Some(live), Some(fresh)) = (&held.versions, &again.versions) {
            differ("versions", format!("{live:?}"), format!("{fresh:?}"));
        }
    }
    found
}

/// `cell`'s extents, as said in a finding.
fn extents(cell: &Cell) -> String {
    let shown: Vec<String> = (cell.extents.iter())
        .map(|(extent, len)| format!("{}.{}:{len}", extent.cell, extent.sequence))
        .collect();
    format!("[{}]", shown.join(" "))
}

/// The 4 KiB filesystem blocks (`DIRECT_BLOCK`) overlapped by `range`.
fn fs_blocks(range: &Range<u64>) -> Range<u64> {
    const BLOCK: u64 = 4096;
    if range.is_empty() {
        return 0..0;
    }
    range.start / BLOCK..range.end.div_ceil(BLOCK)
}

/// Whether every 4 KiB filesystem block of `part` is already allocated by some part kept in `kept`:
/// `Files::found` uses `SEEK_DATA` at 4 KiB block granularity, so an unwritten part sharing a 4 KiB
/// block with a kept part (e.g. a small segment's tail) is counted unread on reopen until read and
/// rejected by CRC (`bucket_cell::cache::Shard::part`).
fn shares_fs_blocks(kept: &BTreeMap<u64, Range<u64>>, part: &Range<u64>) -> bool {
    let needed = fs_blocks(part);
    if needed.is_empty() {
        return false;
    }
    (needed.start..needed.end)
        .all(|block| kept.values().any(|other| fs_blocks(other).contains(&block)))
}

/// What differs of the part caches (the module's docs): the live one's, and the shadow's as it
/// opened (`fresh`'s [`Held::part_cache_opened`]), whatever the shadow's boot kept in it after:
/// the makings it resumed and the uploads it went on with among them (boards 18522, 19027).
fn compare_caches(live: &Held, fresh: &Held) -> Vec<String> {
    let (here, there) = match (&live.part_cache, &fresh.part_cache_opened) {
        (None, None) => return Vec::new(),
        (Some(here), Some(there)) => (here, there),
        (here, there) => {
            let (here, there) = (here.is_some(), there.is_some());
            return vec![format!("a part cache here: {here}; on a fresh daemon: {there}")];
        }
    };
    let mut found = Vec::new();
    let mut shared_block_bytes = 0u64;
    for (disk, (on_disk, there)) in here.shards.iter().zip(&there.shards).enumerate() {
        let Some(on_disk) = on_disk else { continue };
        let Some(there) = there else {
            found.push(format!(
                "part cache disk {disk} initialized here, offline on a fresh daemon"
            ));
            continue;
        };
        let keys: BTreeSet<&String> = on_disk.keys().chain(there.keys()).collect();
        for key in keys {
            // Objects currently being adopted, created, forgotten, or unlinked on `live` may
            // already or still be on disk when the crash-copy is taken mid-syscall (board 20072).
            if here.busy_objects.contains(&(disk, key.clone())) {
                continue;
            }
            let (kept, fresh) = (on_disk.get(key), there.get(key));
            let (kept_parts, fresh_parts): (Option<BTreeSet<u64>>, Option<BTreeSet<u64>>) =
                match (kept, fresh) {
                    (Some(kept), Some(fresh)) => {
                        let kept_set: BTreeSet<u64> = kept.keys().copied().collect();
                        let mut fresh_set: BTreeSet<u64> = BTreeSet::new();
                        for (&part, range) in fresh {
                            // Left by a write cut off (board 19888), or currently being written or
                            // punched on `live` (board 20072).
                            let left = here.left.contains(&(disk, key.clone(), part));
                            let busy_part = here.busy_parts.contains(&(disk, key.clone(), part));
                            if !kept.contains_key(&part)
                                && (left || busy_part || shares_fs_blocks(kept, range))
                            {
                                shared_block_bytes += range.end - range.start;
                            } else {
                                fresh_set.insert(part);
                            }
                        }
                        if kept_set == fresh_set {
                            continue;
                        }
                        (Some(kept_set), Some(fresh_set))
                    }
                    (kept, fresh) => {
                        let kept_set = kept.map(|m| m.keys().copied().collect());
                        let fresh_set = fresh.map(|m| m.keys().copied().collect());
                        if kept_set == fresh_set {
                            continue;
                        }
                        (kept_set, fresh_set)
                    }
                };
            // A copy a fresh daemon finds that this one keeps on another disk, as one an
            // adoption there superseded (board 14755), or none at all, as one it forgot.
            let elsewhere: Vec<usize> = (here.shards.iter().enumerate())
                .filter(|&(other, shard)| {
                    other != disk && shard.as_ref().is_some_and(|m| m.contains_key(key))
                })
                .map(|(other, _)| other)
                .collect();
            let elsewhere = match (&kept_parts, elsewhere.as_slice()) {
                (None, []) => String::new(),
                (None, others) => format!(", kept here on disk {others:?}"),
                (Some(_), _) => String::new(),
            };
            found.push(format!(
                "part cache disk {disk}'s {key}: parts {kept_parts:?} here{elsewhere}, \
                 {fresh_parts:?} on a fresh daemon"
            ));
        }
    }
    if let (Some(here_bytes), Some(there_bytes)) = (here.bytes, there.bytes) {
        for (disk, (shard, &budget)) in here.shards.iter().zip(&here.budgets).enumerate() {
            let Some(on_disk) = shard else { continue };
            let shard_bytes: u64 =
                on_disk.values().flat_map(|parts| parts.values()).map(|r| r.end - r.start).sum();
            if shard_bytes > budget {
                found.push(format!(
                    "part cache disk {disk} holds {shard_bytes} bytes here, past its budget \
                     {budget}"
                ));
            }
        }
        if here_bytes + shared_block_bytes != there_bytes {
            found.push(format!(
                "the part cache holds {here_bytes} bytes here, {there_bytes} on a fresh daemon"
            ));
        }
    }
    found
}

/// What differs of the KEKs (the module's docs): each the live KMS keeps, against its cell's head's
/// as the shadow on `node` unwraps it afresh.
async fn compare_keks(
    node: &madsim::runtime::NodeHandle,
    shadow: &Arc<cladefs::cladefsd::Daemon>,
    live: &Held,
    unpolled_shred_ok: &BTreeSet<CellId>,
) -> Vec<String> {
    let mut found = Vec::new();
    for (cell, generation, kek) in &live.keks {
        let (daemon, cell, generation) = (shadow.clone(), *cell, *generation);
        let unwrapped = node.spawn(async move { daemon.head_kek(cell, generation).await }).await;
        match unwrapped {
            Ok(Ok(HeadKek::Key(head))) if head.expose() == kek.expose() => {}
            Ok(Ok(HeadKek::Key(_))) => found.push(format!(
                "cell {cell}'s KEK of generation {generation} kept here is not its head's"
            )),
            // A cell whose head never landed: nothing to hold its KEK against.
            Ok(Ok(HeadKek::Absent)) => {}
            // Shredded on another host: `CellShredded` propagates asynchronously via `events`
            // polling during the workload, so a host that has not yet observed it (and did not
            // itself acknowledge the shred) legitimately holds the KEK until its next poll.
            // After healing, published shreds are never in `unpolled_shred_ok`.
            Ok(Ok(HeadKek::Shredded)) => {
                if live.shredded_cells.contains(&cell) || !unpolled_shred_ok.contains(&cell) {
                    found.push(format!(
                        "cell {cell}'s KEK of generation {generation}, kept here, unwraps not \
                         from its head on a fresh daemon: cell {cell} is shredded (known_here={})",
                        live.shredded_cells.contains(&cell),
                    ));
                }
            }
            Ok(Err(err)) => found.push(format!(
                "cell {cell}'s KEK of generation {generation}, kept here, unwraps not from its \
                 head on a fresh daemon: {err}"
            )),
            Err(err) => found.push(format!("unwrapping cell {cell}'s KEK: {err}")),
        }
    }
    found
}

/// What the shadow's boot and openings removed from the disk the live daemon left, `before`, and
/// `after_boot` (for part-cache directories, before `open_cell` reads into the small cache and
/// evicts valid cached objects) / `after` (for all other directories), that no state of the live
/// daemon's accounts for (the module's docs). Not the files of objects `fresh`'s part cache kept
/// as it opened ([`Held::part_cache_opened`]), nor their directories: its work evicted them after,
/// as a cache does (an upload its boot goes on with adopting segments, board 19027);
/// [`compare_caches`] holds what it opened with against what the live one keeps.
fn thrown_away(
    live: &Held,
    fresh: &Held,
    before: &BTreeMap<PathBuf, host_fs::mem::Stat>,
    after_boot: &BTreeMap<PathBuf, host_fs::mem::Stat>,
    after: &BTreeMap<PathBuf, host_fs::mem::Stat>,
    disks: &Disks,
) -> Vec<String> {
    // The disk's paths are relative to its root, `/`.
    let relative = |path: &Path| path.strip_prefix("/").unwrap_or(path).to_owned();
    let within = |name: &str| -> Vec<PathBuf> {
        disks.roots.iter().map(|root| relative(&root.join(name))).collect()
    };
    let cells = within("cells");
    // Per-disk POSIX WALs (`<disk>/wal`) rotate segments and prealloc files on boot.
    let wal_dirs = within("wal");
    // What it keeps of others' Peer WALs is its process's: gone with it, by design.
    let peer_wals = within("peer-wal");
    let kept: Vec<PathBuf> = live.open.iter().map(|dir| relative(dir)).collect();
    let busy_cache = live.part_cache.as_ref().is_some_and(|cache| cache.bytes.is_none());
    let shards = &disks.part_cache;
    let shard_roots: Vec<PathBuf> = shards.iter().map(|dir| relative(dir)).collect();
    let uninitialized_shards: Vec<PathBuf> = shards
        .iter()
        .enumerate()
        .filter(|&(i, _)| {
            live.part_cache
                .as_ref()
                .is_some_and(|cache| cache.shards.get(i).is_some_and(Option::is_none))
        })
        .map(|(_, dir)| relative(dir))
        .collect();
    let cache_parts: Vec<PathBuf> = shards
        .iter()
        .flat_map(|dir| {
            [relative(&dir.join("cladefs-parts")), relative(&dir.join("cladefs-superseding"))]
        })
        .collect();
    // Of each shard the shadow's cache opened, the directory of its objects' files, and their keys.
    let opened: Vec<(PathBuf, Vec<&String>)> = match &fresh.part_cache_opened {
        Some(cache) => (shards.iter().zip(&cache.shards))
            .filter_map(|(dir, kept)| {
                Some((relative(&dir.join("cladefs-parts")), kept.as_ref()?.keys().collect()))
            })
            .collect(),
        None => Vec::new(),
    };
    let staged = staged(before);
    let removed = before.keys().filter(|path| {
        let in_shard = shard_roots.iter().any(|dir| path.starts_with(dir));
        let checked = if in_shard { after_boot } else { after };
        !checked.contains_key(*path)
    });
    let unaccounted = removed.filter(|path| {
        // A cell's own files: compared as its state, above. A copy that a hand-over brought is not a
        // cell's.
        let staged = staged.iter().any(|dir| path.starts_with(dir));
        let of_a_cell = cells.iter().any(|cells| {
            path.strip_prefix(cells).is_ok_and(|within| within.components().nth(1).is_some())
        });
        let kept = kept.iter().any(|dir| path.starts_with(dir));
        let uninitialized = uninitialized_shards.iter().any(|dir| path.starts_with(dir));
        let cache_busy = busy_cache && cache_parts.iter().any(|dir| path.starts_with(dir));
        let in_wal = wal_dirs.iter().any(|dir| path.starts_with(dir));
        // An object's file, or a directory holding one, the shadow's cache opened with.
        let evicted = opened.iter().any(|(parts, keys)| {
            let within = path.strip_prefix(parts).ok().and_then(Path::to_str);
            within.is_some_and(|within| {
                keys.iter().any(|key| {
                    key.strip_prefix(within)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                })
            })
        });
        let of_a_peer = peer_wals.iter().any(|dir| path.starts_with(dir));
        !((of_a_cell && !staged)
            || (staged && disks.still_moving)
            || kept
            || uninitialized
            || cache_busy
            || in_wal
            || of_a_peer
            || evicted)
    });
    // A directory removed with what it held: said once.
    let mut said: Vec<&PathBuf> = Vec::new();
    for path in unaccounted {
        log::debug!("reopen: thrown away /{} ({:?})", path.display(), before.get(path));
        if !said.iter().any(|dir| path.starts_with(dir)) {
            said.push(path);
        }
    }
    said.into_iter()
        .map(|path| format!("/{} left here, thrown away by a fresh daemon", path.display()))
        .collect()
}
