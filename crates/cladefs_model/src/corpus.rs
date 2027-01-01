// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Programmatic seed corpus for the unified coverage-guided MadSim simulator.
//!
//! Each seed is authored in readable Rust [`Schedule`]s and encoded into the canonical fixed-width
//! byte tape (`tape::encode_schedule`) so the coverage-guided fuzzer starts from deep, valid,
//! multi-subsystem protocol states (Peer WAL, ephemeral migration, persistent handover,
//! versions/forks/pinned `VersionReader`s/GC, multi-tenant, GCS regional/zonal, a
//! bucket an older build left, multi-disk JBOD, zombies/stale managers, reopen equivalence) on iteration 0.

use super::config::{BucketFaultLevel, ClusterConfig};
use super::coverage_guards::{
    BucketBackend, INITIAL_STORAGE_VERSIONS, RATCHET_POLICIES, SimCellKind, SimCommit, SimFsync,
};
use super::ops::{
    Beside, DiskGovAction, During, HandoverAction, NetFaultKind, Op, PressureAction, Schedule,
    StaleAsk, WriteSize,
};
use super::tape;
use cladefs_config::RatchetPolicy;

/// An ephemeral cell handed over twice, asked for on its target each time before it has it.
pub fn asked_for_on_its_target(seed: u64) -> Schedule {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.ephemeral = true;
    let asked_for = |target_host| Op::HandoverCell {
        cell_idx: 0,
        target_host,
        action: HandoverAction::CommitWithoutPreCopy,
        with_others: false,
        beside: Beside { after: 5, during: During::OpenOnTarget },
    };
    let ops = vec![
        Op::CreateCell {
            host: 0,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            // Persistent so the staged copy stays across `stop_process(dst)` until the handover
            // ends (an ephemeral staged copy from a dead prior boot is swept immediately on boot).
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Uploaded,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 17,
        },
        asked_for(2),
        asked_for(3),
        Op::GuestReadVerify { cell_idx: 0 },
    ];
    base_schedule(seed, cfg, ops)
}

/// The hand-over of `cell_idx` alone, its answer waited for.
fn moved(cell_idx: u8, target_host: u8, action: HandoverAction) -> Op {
    Op::HandoverCell { cell_idx, target_host, action, with_others: false, beside: Beside::WAIT }
}

/// An ephemeral cell copied ahead to a host, moved to two others, and then to that host after all,
/// which has the copy still that no plan of the cell's since is to use.
fn moved_with_a_copy_left_behind(seed: u64) -> Schedule {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.ephemeral = true;
    let ops = vec![
        Op::CreateCell {
            host: 0,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: true,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 23,
        },
        moved(0, 3, HandoverAction::PreCopyAndLeave),
        moved(0, 2, HandoverAction::CommitWithoutPreCopy),
        moved(0, 1, HandoverAction::CommitWithoutPreCopy),
        moved(0, 3, HandoverAction::PreCopyAndCommit),
        Op::GuestReadVerify { cell_idx: 0 },
    ];
    base_schedule(seed, cfg, ops)
}

fn base_schedule(seed: u64, config: ClusterConfig, ops: Vec<Op>) -> Schedule {
    Schedule { madsim_seed: seed, buggify_salt: 0x1234, config, ops, verify_gc_quiet: false }
}

/// Complete seed corpus spanning every active mode, config option, and distributed subsystem.
pub fn all_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    seeds.extend(peer_wal_seeds());
    seeds.extend(ephemeral_and_handover_seeds());
    seeds.extend(gc_forks_and_cleanup_seeds());
    seeds.extend(core_and_config_seeds());
    seeds
}

/// Schedules that reach, a few of them each, what only a `buggify!` site has happen, on in about a
/// seed in five and then firing in one try in five, or two disk calls failing one after the other.
/// MadSim's `replay_corpus_and_report` runs them, enough that no change of the code leaves none;
/// the fuzzers, whom so many alike would only slow, start from [`all_seeds`].
pub fn rare_seeds() -> Vec<Vec<u8>> {
    const TRIES: u64 = 40;
    // Hand-overs whose target may take the cell and never say so, still under way as its source
    // restarts; as its target loses its disk; or as its source restarts, asked of a target that had
    // lost its disk before, and is another host than the one it was to go to.
    let (source, target) = (crashed(1, false), crashed(2, true));
    let kinds =
        [hand_overs(None, source), hand_overs(None, target), hand_overs(Some(target), source)];
    let mut among_peers = ClusterConfig::standard_3host();
    among_peers.ephemeral = true;
    let mut kinds: Vec<_> = kinds.into_iter().map(|ops| (among_peers, ops)).collect();
    // Makings that fail on a failing disk, which keeps them from being cleared too, on hosts that
    // serve no peers: each clears them once its disk works again, as one of many does. Then one
    // that doesn't fail, as every schedule makes a cell.
    let mut alone = ClusterConfig::standard_3host();
    (alone.peers, alone.alternating_zones, alone.ephemeral) = (false, false, false);
    let disk = |io_faults| Op::DiskFault { io_faults, nvme_latency: false, crash_cut: false };
    let making = Op::CreateCell {
        host: 1,
        tenant: 0,
        kind: SimCellKind::Disk,
        fsync: SimFsync::Ordered,
        ephemeral: false,
        large_cap: false,
        short_upload_interval: false,
    };
    let mut makings = vec![making; 8];
    makings.insert(0, disk(true));
    // Hold disk faults across the initial `clear_later` retries (1s + 2s + 4s = 7s) so leftovers
    // stay on disk past `check_reopened` into `verify_nothing_left_over` and are swept once healed.
    makings.extend([
        Op::AdvanceTime { millis: 4000 },
        Op::AdvanceTime { millis: 4000 },
        disk(false),
        making,
    ]);
    kinds.push((alone, makings));
    // Forks that do, each deleted once its disk works again, as no caller knows of it. Of the first
    // of two cells, as a crash may cut a making short.
    kinds.push(leftover_forks_without_peers_spec());
    let tries = (1000..).zip(kinds.iter().cycle().take(kinds.len() * TRIES as usize));
    let schedule = |(seed, &(cfg, ref ops)): (u64, &(ClusterConfig, Vec<Op>))| {
        tape::encode_schedule(&base_schedule(seed, cfg, ops.clone()))
    };
    tries.map(schedule).collect()
}

/// Forks that fail on a failing disk on hosts that serve no peers: a leftover whose retry backs off
/// past `check_reopened` is observed by `verify_nothing_left_over` and swept with no restart
/// (`final_leftover_swept_without_peers`).
fn leftover_forks_without_peers_spec() -> (ClusterConfig, Vec<Op>) {
    let mut alone = ClusterConfig::standard_3host();
    (alone.peers, alone.alternating_zones, alone.ephemeral) = (false, false, false);
    let disk = |io_faults| Op::DiskFault { io_faults, nvme_latency: false, crash_cut: false };
    let making = Op::CreateCell {
        host: 1,
        tenant: 0,
        kind: SimCellKind::Disk,
        fsync: SimFsync::Ordered,
        ephemeral: false,
        large_cap: false,
        short_upload_interval: false,
    };
    let write = Op::GuestWriteCommit {
        cell_idx: 0,
        commit: SimCommit::Uploaded,
        size: WriteSize::Block4K,
        burst_len: 2,
        salt: 81,
    };
    let fork = Op::ForkCell {
        cell_idx: 0,
        ver_idx: 0,
        target_host: 2,
        target_tenant: 0,
        persistent: true,
        fsync: SimFsync::Ordered,
        warm: false,
    };
    let mut forks = vec![making, making, write];
    forks.extend([Op::MakeVersion { cell_idx: 0, keep_last: 0 }, disk(true)]);
    forks.extend([fork; 8]);
    forks.push(disk(false));
    (alone, forks)
}

fn leftover_forks_without_peers(seed: u64) -> Vec<u8> {
    let (cfg, ops) = leftover_forks_without_peers_spec();
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// The cells of [`ephemeral_cells`], by index.
const EPHEMERAL_CELLS: std::ops::Range<u8> = 0..6;

/// Makes ephemeral cells on host 1, each with a commit.
fn ephemeral_cells() -> impl Iterator<Item = Op> {
    written_cells(true)
}

/// As many cells as [`EPHEMERAL_CELLS`], ephemeral or persistent, each written on host 1 and none of it
/// uploaded.
fn written_cells(ephemeral: bool) -> impl Iterator<Item = Op> {
    EPHEMERAL_CELLS.flat_map(move |cell_idx| {
        [
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 81 + cell_idx,
            },
        ]
    })
}

/// Asks, after `before`, for the hand-overs of [`ephemeral_cells`] to host 2, not waiting for the
/// answers; then `end`.
fn hand_overs(before: Option<Op>, end: Op) -> Vec<Op> {
    let mut ops: Vec<Op> = ephemeral_cells().collect();
    ops.extend(before);
    ops.extend(EPHEMERAL_CELLS.map(|cell_idx| Op::HandoverCell {
        cell_idx,
        target_host: 2,
        action: HandoverAction::CommitWithoutPreCopy,
        with_others: false,
        beside: Beside::UNDER_WAY,
    }));
    ops.push(end);
    ops
}

/// Crashes `host`, which starts again at once.
fn crashed(host: u8, lose_disk: bool) -> Op {
    Op::CrashHost { host, lose_disk, restart_now: true }
}

/// Seeds focused on distributed Peer WAL (`Fsync::Wal`, drains, failovers, double loss, cross-AZ
/// preference, 96 KiB multi-part under bucket BlackHole).
pub fn peer_wal_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();

    // 1. Steady-state Peer WAL + 96 KiB multi-part commits under bucket BlackHole + cross-AZ +
    //    controlled SIGTERM backup drain (zero-pause B1 -> B2 handoff).
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.alternating_zones = true;
        cfg.nvme_latency = true;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Wal,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 1,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 2,
            },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::MultiPart96K,
                burst_len: 2,
                salt: 3,
            },
            Op::BucketFault { level: BucketFaultLevel::Healthy },
            // Drain host 2 (zone-0, the cross-zone backup peer for host 1 in zone-1) -> B1 -> B2 handoff!
            Op::DrainHost { host: 2, restart_after: true, lose_disk: true },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 4,
            },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::GuestClose { cell_idx: 0 },
            Op::SyncCell { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(101, cfg, ops)));
    }

    // 2. Uncontrolled writer crash + local NVMe loss -> surviving host remote recovery via
    //    PeerWalCheck + PeerWalFenceAndRead + PeerWalDrop.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.alternating_zones = true;
        cfg.nvme_latency = true;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Wal,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 11,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 12,
            },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Medium16K,
                burst_len: 2,
                salt: 13,
            },
            // Kill writer (host 1) with total local NVMe loss.
            Op::CrashHost { host: 1, lose_disk: true, restart_now: false },
            Op::BucketFault { level: BucketFaultLevel::Healthy },
            // Host 3 takes over and recovers WAL tail remotely from backup peer (host 2).
            Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(102, cfg, ops)));
    }

    // 3. Double-node loss (writer + backup lost) -> WalHeld refusal naming incarnation UUID ->
    //    DeclareWalLost -> survivor recovers cold baseline cleanly.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.alternating_zones = true;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Wal,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 21,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 22,
            },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 23,
            },
            // Simultaneous loss of host 1 (writer, zone-1) and host 2 (cross-zone backup, zone-0).
            Op::CrashHost { host: 1, lose_disk: true, restart_now: false },
            Op::CrashHost { host: 2, lose_disk: true, restart_now: false },
            Op::BucketFault { level: BucketFaultLevel::Healthy },
            // Host 3 tries normal take -> must be refused with WalHeld naming incarnation UUID.
            Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
            Op::DeclareWalLost { cell_idx: 0 },
            Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(103, cfg, ops)));
    }

    // 4. Backup crash failover + writer continues committing + orphan self-drain on backup drain.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.alternating_zones = true;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Wal,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 31,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 32,
            },
            // Crash backup (host 2) -> writer fails over to surviving host 3 / cold storage.
            Op::CrashHost { host: 2, lose_disk: false, restart_now: false },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 33,
            },
            Op::AdvanceTime { millis: 500 },
            Op::RestartHost { host: 2 },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(104, cfg, ops)));
    }

    // 5. A bucket an older build left, under each `[bucket] ratchet`: raised by the hosts' boot, or
    //    by an operator; written before that and after, and after a crash. A cell is made before the
    //    raise and after it. No operator raises it for hosts that are to: they would hide hosts that
    //    can't.
    for (seed, (&policy, storage)) in (105..).zip(
        (RATCHET_POLICIES.iter())
            .flat_map(|policy| INITIAL_STORAGE_VERSIONS.map(|storage| (policy, storage))),
    ) {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.initial_storage = Some(storage);
        cfg.ratchet_policy = policy;
        let create = Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Wal,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        };
        let ops = vec![
            create,
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 41,
            },
            match policy {
                RatchetPolicy::Manual => Op::RatchetBucket,
                RatchetPolicy::Latest => Op::AdvanceTime { millis: 500 },
            },
            create,
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 42,
            },
            Op::CrashHost { host: 1, lose_disk: false, restart_now: true },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    out.push(crash_keeping_a_record_without_its_extents());
    out.extend(far_behind_bucket_seeds());
    out.extend(model_bookkeeping_seeds());
    out.extend(uploaded_extent_freed_seeds());
    out.extend(aimed_seeds().into_iter().map(|aimed| aimed.tape));
    // One of each: what the others reach is the same.
    out.extend(sought().iter().map(|sought| (sought.schedule)(1)));
    out
}

/// A writer whose host loses power with a commit's record on its disk, and not all of the large
/// extents the record names, its flush having synced neither: its own log is not whole, and its
/// backup has the commit. The schedule as `ci-cbda1dc1` found it, by a cell that no host took again.
fn crash_keeping_a_record_without_its_extents() -> Vec<u8> {
    let created = |fsync| Op::CreateCell {
        host: 1,
        tenant: 0,
        kind: SimCellKind::Disk,
        fsync,
        ephemeral: false,
        large_cap: false,
        short_upload_interval: false,
    };
    let mut cfg = ClusterConfig::standard_3host();
    cfg.scoped_site = true;
    cfg.part_cache = false;
    cfg.compress_segments = false;
    cfg.defer_warm = true;
    cfg.inline_cleanup = false;
    cfg.initial_storage = Some(INITIAL_STORAGE_VERSIONS[0]);
    cfg.nvme_latency = true;
    cfg.background_collector = true;
    let ops = vec![
        created(SimFsync::Wal),
        Op::RatchetBucket,
        Op::StaleManagerAsk { cell_idx: 238, host: 2, ask: StaleAsk::Delete, pause: true },
        Op::GuestWriteCommit {
            cell_idx: 3,
            commit: SimCommit::Ordered,
            size: WriteSize::LargeExtent,
            burst_len: 2,
            salt: 226,
        },
        Op::CrashHost { host: 1, lose_disk: false, restart_now: false },
        Op::PlaceCell { cell_idx: 0 },
        created(SimFsync::Ordered),
        Op::CollectPass { cell_idx: 0, one_cell: false, kill_midway: false },
        created(SimFsync::Ordered),
        Op::RestartHost { host: 1 },
    ];
    tape::encode_schedule(&Schedule {
        madsim_seed: 2_164_129_839,
        buggify_salt: 0x1dff,
        config: cfg,
        ops,
        verify_gc_quiet: false,
    })
}

/// A cell whose backup died with commits the bucket lacks, its owner still at a take that its caller
/// gave up on: healed, the owner refuses the next for that take's sake, not for the Peer WAL's, and
/// its head names the dead backup all the same (board 20041).
fn busy_owner_of_dead_backup(seed: u64) -> Vec<u8> {
    let write = |commit, burst_len, salt| Op::GuestWriteCommit {
        cell_idx: 0,
        commit,
        size: WriteSize::Block4K,
        burst_len,
        salt,
    };
    let mut cfg = ClusterConfig::standard_3host();
    cfg.alternating_zones = true;
    let mut ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Wal,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        // Open until its backup, host 2 of the other zone, is attached, which a guest of one write
        // closes too soon for.
        Op::GuestOpen { cell_idx: 0 },
        write(SimCommit::Uploaded, 1, 121),
        write(SimCommit::Ordered, 2, 122),
        Op::BucketFault { level: BucketFaultLevel::BlackHole },
        Op::CrashHost { host: 2, lose_disk: true, restart_now: true },
        Op::GuestClose { cell_idx: 0 },
        // An opening that waits for the bucket, and the take for the opening, longer than their
        // callers do.
        Op::GuestReadVerify { cell_idx: 0 },
        Op::TakeCell { cell_idx: 0, target_host: 1, force_drop_wal: false },
    ];
    // Out of reach for so long that they are at it still some seconds after it heals.
    ops.extend([Op::AdvanceTime { millis: 4000 }; 5]);
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A writer whose bucket takes nothing goes as far ahead of it as its peer has room for, many small
/// commits or few large ones, then waits; lost there, its cell is another host's with every commit
/// answered, and, not lost, it goes on once the bucket is back (board 19613).
fn far_behind_bucket_seeds() -> Vec<Vec<u8>> {
    let write = |size, burst_len, salt| Op::GuestWriteCommit {
        cell_idx: 0,
        commit: SimCommit::Ordered,
        size,
        burst_len,
        salt,
    };
    let taken = [
        Op::CrashHost { host: 1, lose_disk: true, restart_now: false },
        Op::BucketFault { level: BucketFaultLevel::Healthy },
        Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
    ];
    let goes_on = [
        Op::BucketFault { level: BucketFaultLevel::Healthy },
        Op::SyncCell { cell_idx: 0 },
        write(WriteSize::Block4K, 4, 59),
    ];
    let mut out = Vec::new();
    for (size, bursts) in [(WriteSize::Block4K, 5), (WriteSize::MultiPart96K, 1)] {
        for ending in [&taken, &goes_on] {
            let mut cfg = ClusterConfig::standard_3host();
            cfg.low_recovery_limit = true;
            let mut ops = vec![
                Op::CreateCell {
                    host: 1,
                    tenant: 0,
                    kind: SimCellKind::Disk,
                    fsync: SimFsync::Wal,
                    ephemeral: false,
                    large_cap: false,
                    short_upload_interval: false,
                },
                Op::GuestOpen { cell_idx: 0 },
                Op::GuestWriteCommit {
                    cell_idx: 0,
                    commit: SimCommit::Uploaded,
                    size: WriteSize::Block4K,
                    burst_len: 1,
                    salt: 50,
                },
                // The first commit its peer answers attaches it, which writes the cell's head.
                write(WriteSize::Block4K, 1, 49),
                Op::BucketFault { level: BucketFaultLevel::BlackHole },
            ];
            ops.extend((0..bursts).map(|burst| write(size, 4, 51 + burst)));
            ops.extend_from_slice(ending);
            ops.push(Op::GuestReadVerify { cell_idx: 0 });
            out.push(tape::encode_schedule(&base_schedule(120 + out.len() as u64, cfg, ops)));
        }
    }
    out
}

/// Schedules whose daemons did as asked while the model expected an extent it shouldn't have
/// (board 19583), as the nightly hunt found them.
fn model_bookkeeping_seeds() -> Vec<Vec<u8>> {
    let wal_cell = Op::CreateCell {
        host: 1,
        tenant: 0,
        kind: SimCellKind::Disk,
        fsync: SimFsync::Wal,
        ephemeral: false,
        large_cap: false,
        short_upload_interval: false,
    };
    let write = |size, burst_len, salt| Op::GuestWriteCommit {
        cell_idx: 0,
        commit: SimCommit::Ordered,
        size,
        burst_len,
        salt,
    };
    let free = Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered };
    let read = Op::GuestReadVerify { cell_idx: 0 };
    let blackhole = Op::BucketFault { level: BucketFaultLevel::BlackHole };
    let healthy = Op::BucketFault { level: BucketFaultLevel::Healthy };
    let mut quiet = ClusterConfig::standard_3host();
    quiet.ephemeral = false;
    quiet.buggify = false;

    // 1. A read settles an extent of a Peer WAL cell, which is then freed: after a forced take.
    let settled_after_forced_take = vec![
        wal_cell,
        write(WriteSize::Block4K, 1, 0),
        Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: true },
        read,
        free,
    ];
    // 2. The same after a commit that failed as the backup crashed.
    let settled_after_backup_crash = vec![
        wal_cell,
        Op::GuestOpen { cell_idx: 0 },
        blackhole,
        write(WriteSize::Block4K, 1, 0),
        healthy,
        Op::CrashHost { host: 2, lose_disk: true, restart_now: false },
        Op::SyncCell { cell_idx: 0 },
        read,
        free,
    ];
    // 3. A forced take times out while the bucket is away, the owner goes on acknowledging
    //    writes, and the take lands, dropping them, once the bucket answers.
    let mut buggified = ClusterConfig::standard_3host();
    buggified.compress_segments = false;
    buggified.defer_warm = true;
    buggified.inline_cleanup = false;
    buggified.nvme_latency = true;
    let forced_take_lands_late = vec![
        wal_cell,
        Op::GuestOpen { cell_idx: 0 },
        write(WriteSize::Block4K, 2, 0x20),
        blackhole,
        write(WriteSize::Block4K, 2, 0x20),
        write(WriteSize::Block4K, 4, 0x21),
        write(WriteSize::Block4K, 2, 0x20),
        Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: true },
        write(WriteSize::Block4K, 2, 0x21),
        write(WriteSize::Block4K, 4, 0),
        write(WriteSize::MultiPart96K, 2, 3),
        write(WriteSize::Block4K, 4, 0x21),
        write(WriteSize::Block4K, 2, 0x21),
        write(WriteSize::Block4K, 2, 0x21),
        write(WriteSize::Block4K, 1, 0xa7),
        healthy,
        write(WriteSize::Block4K, 2, 0x21),
        Op::CrashHost { host: 1, lose_disk: false, restart_now: false },
    ];

    // ci-d20afa1e (`madsim_distributed_swarm`): host 1 writes 5 Peer WAL commits in epoch 2,
    // host 2 takes with `force_drop_wal` and commits 1 extent backed up on host 1 in epoch 3,
    // then host 1 takes the cell back while still holding its stale epoch-2 local WAL at seq 5.
    // `Takeover::recover` must drop the stale epoch-2 WAL and restore epoch 3 from host 1's peer
    // replica rather than keeping epoch 2 because `5 >= 1`.
    let mut stale_local_cfg = buggified;
    stale_local_cfg.buggify = false;
    let stale_local_wal_after_force_drop = vec![
        wal_cell,
        write(WriteSize::Block4K, 4, 51),
        Op::GuestOpen { cell_idx: 0 },
        write(WriteSize::Block4K, 3, 111),
        write(WriteSize::Block4K, 3, 111),
        write(WriteSize::Block4K, 4, 33),
        write(WriteSize::Block4K, 2, 32),
        Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: true },
        write(WriteSize::Block4K, 2, 33),
        Op::GuestReadVerify { cell_idx: 0 },
        Op::TakeCell { cell_idx: 0, target_host: 1, force_drop_wal: false },
        write(WriteSize::Block4K, 1, 110),
    ];

    [
        base_schedule(0, quiet, settled_after_forced_take),
        base_schedule(0, quiet, settled_after_backup_crash),
        base_schedule(0x1900_0065, buggified, forced_take_lands_late),
        base_schedule(0x1900_0065, stale_local_cfg, stale_local_wal_after_force_drop),
    ]
    .iter()
    .map(tape::encode_schedule)
    .collect()
}

/// A schedule for one thing, which it has to reach: what another reaches says nothing of it.
pub struct Aimed {
    pub tape: Vec<u8>,
    /// The milestones it must reach, each.
    pub reaches: &'static [&'static str],
}

/// The schedules that MadSim's `replay_corpus_and_report` holds to what they are for.
pub fn aimed_seeds() -> Vec<Aimed> {
    let mut out = left_log_seeds();
    out.extend(peer_wal_gone_seeds());
    out
}

/// Maximum seeds per search. About one in a hundred reaches the rarest condition.
pub const SOUGHT_AMONG: u64 = 2000;

/// A schedule for one thing that only some seeds reach, a crash or a wait having to fall just so.
/// Which do, any change of the code changes: MadSim's `replay_corpus_and_report` looks for one.
pub struct Sought {
    pub schedule: fn(u64) -> Vec<u8>,
    /// The milestones that one seed must reach, all of them.
    pub reaches: &'static [&'static str],
}

pub fn sought() -> Vec<Sought> {
    vec![
        Sought { schedule: unanswered_forced_take, reaches: &["wal_dropped_by_a_dying_daemon"] },
        Sought {
            schedule: peer_wal_dropped_by_a_refused_take,
            reaches: &["wal_dropped_by_a_refused_take", "settled_by_a_sync"],
        },
        Sought {
            schedule: |seed| {
                refused_forced_take(BucketBackend::InMemory, BucketFaultLevel::Healthy, seed)
            },
            reaches: &["wal_dropped_by_a_refused_take"],
        },
        Sought {
            schedule: |seed| {
                refused_forced_take(BucketBackend::InMemory, BucketFaultLevel::Healthy, seed)
            },
            reaches: &["wal_kept_by_a_refused_drop"],
        },
        Sought {
            schedule: |seed| {
                refused_forced_take(BucketBackend::GcsRegional, BucketFaultLevel::BlackHole, seed)
            },
            reaches: &["wal_kept_by_a_refused_drop"],
        },
        Sought {
            schedule: |seed| {
                refused_forced_take(BucketBackend::GcsZonal, BucketFaultLevel::BlackHole, seed)
            },
            reaches: &["wal_kept_by_a_refused_drop"],
        },
        Sought {
            schedule: handed_over_from_a_lost_disk,
            reaches: &["handover_committed", "synced_beside_a_left_log"],
        },
        Sought {
            schedule: busy_owner_of_dead_backup,
            reaches: &["final_take_refused_beside_dead_backup"],
        },
        Sought { schedule: late_version, reaches: &["told_version_dropped_late"] },
        Sought {
            schedule: |seed| rebooted_daemon(seed, Op::SyncCell { cell_idx: 0 }),
            reaches: &["synced_since_a_reboot"],
        },
        Sought {
            schedule: |seed| rebooted_daemon(seed, Op::MakeVersion { cell_idx: 0, keep_last: 0 }),
            reaches: &["version_made_since_a_reboot"],
        },
        Sought {
            schedule: leftover_forks_without_peers,
            reaches: &["final_leftover_swept_without_peers"],
        },
    ]
}

/// What a host tells of a cell that another host has a log of (board 20040). Host 1 commits what the
/// bucket hasn't, host 3 takes the cell without it, and host 1 takes it back: it goes on from its
/// own log, unless a commit of host 3's is in the bucket (rule `wal_follows`). The bucket fails from
/// before host 1 commits, its guest let in already, until it is dead, its files written: it would
/// upload the commit before host 3 asks.
fn left_log_seeds() -> Vec<Aimed> {
    let write = |commit| Op::GuestWriteCommit {
        cell_idx: 0,
        commit,
        size: WriteSize::Block4K,
        burst_len: 1,
        salt: 0x31,
    };
    let free = Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered };
    let take = |target_host| Op::TakeCell { cell_idx: 0, target_host, force_drop_wal: false };
    let take_without_wal = Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: true };
    let read = Op::GuestReadVerify { cell_idx: 0 };
    let sync = Op::SyncCell { cell_idx: 0 };
    let version = Op::MakeVersion { cell_idx: 0, keep_last: 0 };
    let plan = |target_host, action| Op::HandoverCell {
        cell_idx: 0,
        target_host,
        action,
        with_others: false,
        beside: Beside::WAIT,
    };
    // Has the copy its target left dropped, and the cell left where it is.
    let drop_left = plan(1, HandoverAction::PreCopyAndCancel);
    let hand_over = plan(2, HandoverAction::PreCopyAndCommit);
    let lose_left = Op::CrashHost { host: 1, lose_disk: true, restart_now: true };
    let mut quiet = ClusterConfig::standard_3host();
    quiet.ephemeral = false;
    quiet.buggify = false;

    // What becomes of the cell from there, and of the log host 1 has.
    let (home, away) = (take(1), take(2));
    let (ordered, wal) = ((SimFsync::Ordered, take(3)), (SimFsync::Wal, take_without_wal));
    let cases: [(_, &[Op], &[_]); 7] = [
        // With nothing to upload, a sync leaves it, and host 1 goes on from it: what it has then is
        // for good once it syncs too, as host 3 had no commit of its own.
        (
            ordered,
            &[sync, read, home, read, sync, read, away, read],
            &["synced_beside_a_left_log", "left_log_went_on", "settled_by_a_sync"],
        ),
        // A version is a commit too, and ends it, as one of its guest's does.
        (ordered, &[version, read, home, read], &["settled_by_a_version", "stale_copy_dropped"]),
        (ordered, &[write(SimCommit::Uploaded), read, home, read], &["stale_copy_dropped"]),
        // Dropped, it is gone.
        (
            ordered,
            &[drop_left, sync, read, away, read],
            &["stale_copy_dropped", "settled_by_a_sync"],
        ),
        // So it is once the cell is made on host 1 again, which has another log of it then.
        (
            ordered,
            &[drop_left, home, read, away, read, sync],
            &["stale_copy_dropped", "settled_by_a_sync"],
        ),
        // Who is handed the cell by host 3, or takes it without the Peer WAL, has no more of it than
        // host 3 had: with host 1's disk it is gone.
        (
            ordered,
            &[hand_over, lose_left, take(3), read, sync],
            &["handover_committed", "settled_by_a_sync"],
        ),
        (wal, &[lose_left, away, read, sync], &["wal_force_dropped", "settled_by_a_sync"]),
    ];
    let mut out = Vec::new();
    // A write host 3 reads absent, and the free of an uploaded extent, which it reads there still.
    for left in [write(SimCommit::Ordered), free] {
        for ((fsync, take_from_it), then, reaches) in cases {
            let mut ops = vec![
                Op::CreateCell {
                    host: 1,
                    tenant: 0,
                    kind: SimCellKind::Disk,
                    fsync,
                    ephemeral: false,
                    large_cap: false,
                    short_upload_interval: false,
                },
                Op::GuestOpen { cell_idx: 0 },
                write(SimCommit::Uploaded),
                Op::BucketFault { level: BucketFaultLevel::BlackHole },
                left,
                Op::AdvanceTime { millis: 300 },
                Op::CrashHost { host: 1, lose_disk: false, restart_now: false },
                Op::BucketFault { level: BucketFaultLevel::Healthy },
                take_from_it,
                read,
                Op::RestartHost { host: 1 },
            ];
            ops.extend_from_slice(then);
            // One whose hand-over is left to land, where others have its caller abort it at once.
            let tape = tape::encode_schedule(&base_schedule(3, quiet, ops));
            out.push(Aimed { tape, reaches });
        }
    }
    out
}

/// A take told to drop the Peer WAL whose host dies of a crash cut, before it answers and at any
/// point of it (board 20040), sought for one past its change of the head: the WAL may be gone,
/// though nobody was told so.
fn unanswered_forced_take(seed: u64) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Wal,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestOpen { cell_idx: 0 },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 0,
        },
        Op::DiskFault { io_faults: false, nvme_latency: false, crash_cut: true },
        Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: true },
    ];
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A take told to drop the Peer WAL, refused as its host's disk fails: before it changes the head,
/// which leaves the WAL and all it was told, or after. With the bucket out too, it is the first, and
/// what the bucket holds tells so, whichever it is.
fn refused_forced_take(bucket: BucketBackend, level: BucketFaultLevel, seed: u64) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    (cfg.buggify, cfg.bucket) = (false, bucket);
    let disk = |io_faults| Op::DiskFault { io_faults, nvme_latency: false, crash_cut: false };
    let take =
        |target_host, force_drop_wal| Op::TakeCell { cell_idx: 0, target_host, force_drop_wal };
    let read = Op::GuestReadVerify { cell_idx: 0 };
    let ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Wal,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 0,
        },
        Op::BucketFault { level },
        disk(true),
        take(2, true),
        disk(false),
        Op::BucketFault { level: BucketFaultLevel::Healthy },
        read,
        take(3, false),
        read,
    ];
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A Peer WAL gone with a commit that no host's log has either: by a take told to drop it that then
/// failed, and by its backup declared lost. Host 3 takes the cell after, which gives it no log of that
/// commit, and what host 1, its disk lost, reads and syncs from there on is for good.
fn peer_wal_gone_seeds() -> Vec<Aimed> {
    vec![Aimed {
        tape: peer_wal_declared_lost(0),
        reaches: &["wal_declared_lost", "settled_by_a_sync"],
    }]
}

fn peer_wal_dropped_by_a_refused_take(seed: u64) -> Vec<u8> {
    let disk = |io_faults| Op::DiskFault { io_faults, nvme_latency: false, crash_cut: false };
    let take = Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: true };
    let lose_writer = Op::CrashHost { host: 1, lose_disk: true, restart_now: true };
    peer_wal_gone(seed, &[disk(true), take, disk(false), lose_writer])
}

fn peer_wal_declared_lost(seed: u64) -> Vec<u8> {
    let lose = |host| Op::CrashHost { host, lose_disk: true, restart_now: false };
    // Refused, as the cell's WAL is held by a backup that is gone.
    let take = Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false };
    let declare = Op::DeclareWalLost { cell_idx: 0 };
    let restart = Op::RestartHost { host: 1 };
    peer_wal_gone(seed, &[lose(1), lose(2), take, declare, restart])
}

/// A cell of host 1's whose Peer WAL, on host 2, alone has a free, until `gone`.
fn peer_wal_gone(seed: u64, gone: &[Op]) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    (cfg.buggify, cfg.alternating_zones) = (false, true);
    let take = |target_host| Op::TakeCell { cell_idx: 0, target_host, force_drop_wal: false };
    let write = |commit| Op::GuestWriteCommit {
        cell_idx: 0,
        commit,
        size: WriteSize::Block4K,
        burst_len: 1,
        salt: 0x41,
    };
    let bucket = |level| Op::BucketFault { level };
    let mut ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Wal,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestOpen { cell_idx: 0 },
        write(SimCommit::Uploaded),
        write(SimCommit::Ordered),
        bucket(BucketFaultLevel::BlackHole),
        Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered },
        bucket(BucketFaultLevel::Healthy),
    ];
    ops.extend_from_slice(gone);
    ops.extend_from_slice(&[
        take(3),
        take(1),
        Op::GuestReadVerify { cell_idx: 0 },
        Op::SyncCell { cell_idx: 0 },
    ]);
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A version told made, dropped by a making asked for before it, which gave no answer and landed
/// after it (board 20058): the bucket is out while that one is asked for, and it keeps one alone. It
/// must wait long enough, once the bucket is back, for the other to land.
fn late_version(seed: u64) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    (cfg.ephemeral, cfg.buggify) = (false, false);
    let ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Uploaded,
            size: WriteSize::Block4K,
            burst_len: 1,
            salt: 0x58,
        },
        Op::BucketFault { level: BucketFaultLevel::BlackHole },
        Op::MakeVersion { cell_idx: 0, keep_last: 1 },
        Op::BucketFault { level: BucketFaultLevel::Healthy },
        Op::MakeVersion { cell_idx: 0, keep_last: 0 },
    ];
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A hand-over whose source loses its disk once its target has the cell, before anyone hears so: the
/// target has the log it was handed all the same, so what another host reads and syncs is not for
/// good.
fn handed_over_from_a_lost_disk(seed: u64) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Uploaded,
            size: WriteSize::Block4K,
            burst_len: 1,
            salt: 0x42,
        },
        Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered },
        Op::HandoverCell {
            cell_idx: 0,
            target_host: 2,
            action: HandoverAction::PreCopyAndCommit,
            with_others: false,
            beside: Beside { after: 10, during: During::LoseSource },
        },
        Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
        Op::GuestReadVerify { cell_idx: 0 },
        Op::SyncCell { cell_idx: 0 },
    ];
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A sync, or a version's making, `asked` and told done by a daemon started since the last step, its
/// host dead of a crash cut as it was asked, and up again within the step (board 20040): it uploaded
/// what the crash left, not what the daemon before it was told.
fn rebooted_daemon(seed: u64, asked: Op) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let write =
        |commit, size| Op::GuestWriteCommit { cell_idx: 0, commit, size, burst_len: 1, salt: 7 };
    let ops = vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: true,
            short_upload_interval: true,
        },
        write(SimCommit::Uploaded, WriteSize::Block4K),
        Op::DiskFault { io_faults: false, nvme_latency: true, crash_cut: true },
        write(SimCommit::Ordered, WriteSize::LargeExtent),
        Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered },
        asked,
        Op::DiskFault { io_faults: false, nvme_latency: false, crash_cut: false },
        Op::TakeCell { cell_idx: 0, target_host: 1, force_drop_wal: false },
        Op::GuestReadVerify { cell_idx: 0 },
    ];
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// An extent the bucket has, freed by a commit the bucket hasn't, is gone for its own host's next
/// read: from the free's commit on, not from its upload on.
fn uploaded_extent_freed_seeds() -> Vec<Vec<u8>> {
    let mut quiet = ClusterConfig::standard_3host();
    quiet.ephemeral = false;
    quiet.buggify = false;
    let schedule = |fsync| {
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 0,
            },
            Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        tape::encode_schedule(&base_schedule(0, quiet, ops))
    };
    vec![schedule(SimFsync::Ordered), schedule(SimFsync::Wal)]
}

/// Seeds focused on the handover of cells of either kind (pre-copy / cancel / quiesce / receive /
/// finish / abort), and decommission.
pub fn ephemeral_and_handover_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();

    // 1. Ephemeral create -> write -> live copy -> write -> handover -> back again!
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        cfg.extra_rw_disks = 1;
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: true,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 51,
            },
            moved(0, 1, HandoverAction::PreCopyAndLeave),
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 52,
            },
            moved(0, 2, HandoverAction::PreCopyAndCommit),
            Op::GuestReadVerify { cell_idx: 0 },
            moved(0, 1, HandoverAction::CommitWithoutPreCopy),
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(201, cfg, ops)));
    }

    // 2. Ephemeral handover abort + disk wipe + DecommissionHost.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: true,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 61,
            },
            moved(0, 1, HandoverAction::PreCopyAndCancel),
            moved(0, 1, HandoverAction::StartAndAbort),
            Op::CrashHost { host: 0, lose_disk: true, restart_now: true },
            Op::DecommissionHost { inc_idx: 0 },
            Op::InspectHost { host: 1 },
        ];
        out.push(tape::encode_schedule(&base_schedule(202, cfg, ops)));
    }

    // 2b. Hand-overs disturbed in each way, each cell written before it, of either kind, moved
    // alone and in groups.
    for (seed, during) in (0u8..).zip(During::ALL) {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        let create = |kind, ephemeral| Op::CreateCell {
            host: 0,
            tenant: 0,
            kind,
            fsync: SimFsync::Ordered,
            ephemeral,
            large_cap: false,
            short_upload_interval: false,
        };
        let write = |cell_idx, commit| Op::GuestWriteCommit {
            cell_idx,
            commit,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 90 + seed,
        };
        // The target is given up before it has the cell.
        let after = if during == During::DecommissionTarget { 1 } else { 5 + seed % 5 };
        let beside = Beside { after, during };
        let kind = if seed % 2 == 0 { SimCellKind::Disk } else { SimCellKind::Memory };
        let ops = vec![
            create(kind, true),
            create(SimCellKind::Disk, true),
            create(SimCellKind::Disk, false),
            write(0, SimCommit::Uploaded),
            write(1, SimCommit::Uploaded),
            write(2, SimCommit::Uploaded),
            Op::HandoverCell {
                cell_idx: 0,
                target_host: 2,
                action: HandoverAction::CommitWithoutPreCopy,
                with_others: false,
                beside,
            },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::HandoverCell {
                cell_idx: 1,
                target_host: 3,
                action: HandoverAction::CommitWithoutPreCopy,
                with_others: true,
                beside,
            },
            Op::GuestReadVerify { cell_idx: 1 },
        ];
        out.push(tape::encode_schedule(&base_schedule(210 + u64::from(seed), cfg, ops)));
    }

    // One such run in ten opens the cell on its target only once its move is over, by its timing
    // alone: several, for a change of the daemon's timing not to leave the corpus without.
    for seed in 250..=253 {
        out.push(tape::encode_schedule(&asked_for_on_its_target(seed)));
    }

    // A live copy that nobody ended, and the cell moved since. Steps in this order are too rare in
    // random runs (1 in 600).
    for seed in 255..=258 {
        out.push(tape::encode_schedule(&moved_with_a_copy_left_behind(seed)));
    }

    // 2c. A guest's last commit made with its cell's disk out, the cell then closed, or moved.
    for (seed, moves) in [(240, false), (241, true)] {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        let write = |commit| Op::GuestWriteCommit {
            cell_idx: 0,
            commit,
            size: WriteSize::Block4K,
            burst_len: 1,
            salt: 110,
        };
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: true,
                large_cap: false,
                short_upload_interval: false,
            },
            write(SimCommit::Uploaded),
            Op::TakeDiskOut { cell_idx: 0 },
            write(SimCommit::Ordered),
            if moves {
                moved(0, 2, HandoverAction::CommitWithoutPreCopy)
            } else {
                Op::GuestClose { cell_idx: 0 }
            },
            Op::AdvanceTime { millis: 2000 },
            Op::DiskFault { io_faults: false, nvme_latency: false, crash_cut: false },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 2d. An ephemeral cell's hand-over whose caller gives up while the bucket is out of reach, and
    //     which its source begins all the same once it is back (board 19956).
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        let ops = vec![
            Op::CreateCell {
                host: 3,
                tenant: 1,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: true,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            moved(0, 1, HandoverAction::CommitWithoutPreCopy),
        ];
        out.push(tape::encode_schedule(&base_schedule(204, cfg, ops)));
    }

    // 2e. A live copy forgotten by its source's restart, then a hand-over to another host, copied
    //     ahead only or, the bucket out of reach, begun with no answer, and the disk of either
    //     target lost since: the cell is on its source at the end, which then hands it over.
    for (seed, answered, lost) in
        [(205, true, None), (206, false, None), (207, false, Some(1)), (208, false, Some(2))]
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        cfg.buggify = false;
        let mut ops = vec![
            Op::CreateCell {
                host: 3,
                tenant: 1,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: true,
                large_cap: false,
                short_upload_interval: false,
            },
            moved(0, 1, HandoverAction::PreCopyAndLeave),
            crashed(3, false),
        ];
        if answered {
            ops.push(moved(0, 2, HandoverAction::PreCopyAndLeave));
        } else {
            ops.push(Op::BucketFault { level: BucketFaultLevel::BlackHole });
            ops.push(moved(0, 2, HandoverAction::CommitWithoutPreCopy));
        }
        ops.extend(lost.map(|host| crashed(host, true)));
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 2e. A persistent cell written and moved at once, that nobody opens on its target before that
    //     host drains and its disk goes (board 20186). Two of each: a run takes the move back now
    //     and then. No zombie's put is held, which would outlast the drain's bound.
    for (seed, fsync) in (260..).zip([SimFsync::Ordered, SimFsync::Wal].repeat(2)) {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.buggify = false;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            // At it until the move closes the cell, with commits not uploaded yet.
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 3,
                salt: 111,
            },
            Op::HandoverCell {
                cell_idx: 0,
                target_host: 2,
                action: HandoverAction::CommitWithoutPreCopy,
                with_others: false,
                beside: Beside::WAIT,
            },
            Op::DrainHost { host: 2, restart_after: true, lose_disk: true },
            Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 2f. Hand-overs whose target is cut off from their source, which knows of its offers alone as it
    //     restarts, and takes them back (board 19639); or whose source's disk is lost with all it had
    //     of the cells, or its target's, which comes back as another host (board 19633). Then the
    //     cells that are left go to a third host.
    for (seed, end) in [(219, crashed(1, false)), (220, crashed(1, true)), (221, crashed(2, true))]
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        cfg.buggify = false;
        let cut_off = Op::NetworkFault { kind: NetFaultKind::Shifting { host_a: 1, host_b: 2 } };
        let mut ops = hand_overs(Some(cut_off), end);
        ops.push(Op::NetworkFault { kind: NetFaultKind::Heal });
        let on = |cell_idx| moved(cell_idx, 3, HandoverAction::CommitWithoutPreCopy);
        ops.extend(EPHEMERAL_CELLS.map(on));
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 2g. Deletions of cells on their source from under their hand-overs: offered, their target cut
    //     off, or as the move goes on. A cell that isn't gone then is whole, wherever it is.
    for (seed, cut) in [(222, true), (223, false)] {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        cfg.buggify = false;
        let mut ops: Vec<Op> = ephemeral_cells().collect();
        if cut {
            let kind = NetFaultKind::Shifting { host_a: 1, host_b: 2 };
            ops.push(Op::NetworkFault { kind });
        }
        ops.extend(EPHEMERAL_CELLS.map(|cell_idx| Op::HandoverCell {
            cell_idx,
            target_host: 2,
            action: HandoverAction::CommitWithoutPreCopy,
            with_others: false,
            beside: Beside { after: 2 + 3 * cell_idx, during: During::DeleteOnSource },
        }));
        ops.push(Op::NetworkFault { kind: NetFaultKind::Heal });
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 2h. Persistent cells taken on their target, each at the token that its plan would move it to,
    //     before its move: cut off from its source, or as the move goes on. What is asked for the move
    //     then says that the cell isn't there by it, as its last commits aren't.
    for (seed, cut) in [(234, true), (235, false)] {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.buggify = false;
        let mut ops: Vec<Op> = written_cells(false).collect();
        if cut {
            let kind = NetFaultKind::Shifting { host_a: 1, host_b: 2 };
            ops.push(Op::NetworkFault { kind });
        }
        ops.extend(EPHEMERAL_CELLS.map(|cell_idx| Op::HandoverCell {
            cell_idx,
            target_host: 2,
            action: HandoverAction::CommitWithoutPreCopy,
            with_others: false,
            beside: Beside { after: 1 + cell_idx, during: During::TakeOnTarget },
        }));
        ops.push(Op::NetworkFault { kind: NetFaultKind::Heal });
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 3. Persistent cell handover: PreCopyAndCancel, StartAndAbort, PreCopyAndCommit, CommitWithoutPreCopy.
    {
        let cfg = ClusterConfig::standard_3host();
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 71,
            },
            moved(0, 1, HandoverAction::PreCopyAndCancel),
            moved(0, 1, HandoverAction::StartAndAbort),
            moved(0, 1, HandoverAction::PreCopyAndCommit),
            Op::GuestReadVerify { cell_idx: 0 },
            moved(0, 2, HandoverAction::CommitWithoutPreCopy),
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(203, cfg, ops)));
    }

    // 3b. Hand-overs that began and can't be received, their target cut off from their source, and
    //     whose cells are dropped from the source after, its disk failing some of the drops partway,
    //     which leaves those cells in doubt (board 19981). A cell is dropped once its hand-over is
    //     settled: the source refuses it before, with nothing removed
    //     (`cells_that_moved_and_one_that_did_not_are_told_apart`).
    for seed in 209..=218 {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.buggify = false;
        let cells = 0..6;
        let mut ops = Vec::new();
        for cell_idx in cells.clone() {
            ops.push(Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            });
            ops.push(Op::GuestWriteCommit {
                cell_idx,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 73 + cell_idx,
            });
        }
        ops.push(Op::NetworkFault { kind: NetFaultKind::Shifting { host_a: 1, host_b: 2 } });
        ops.extend(cells.clone().map(|cell_idx| Op::HandoverCell {
            cell_idx,
            target_host: 2,
            action: HandoverAction::CommitWithoutPreCopy,
            with_others: false,
            beside: Beside::WAIT,
        }));
        ops.push(Op::DiskFault { io_faults: true, nvme_latency: false, crash_cut: false });
        ops.extend(cells.map(|cell_idx| Op::DropCell { cell_idx }));
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 10. ci-d20afa1e (`madsim_ephemeral_and_handover`): `ForgetTenantKeys` on host 1 after
    //     dropping tenant 1's cell must still let host 1 reopen that cell's uploaded version once
    //     the KMS answers for tenant 1 again (`versions::admitted` must not short-circuit on soft
    //     tenant revocations before KMS unwrap), both mid-schedule (`OpenVersionReader`) and in
    //     `heal_and_verify::verify_versions`.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.peers = true;
        cfg.scoped_site = true;
        cfg.tight_part_cache = true;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 1,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::MakeVersion { cell_idx: 0, keep_last: 0 },
            Op::DropCell { cell_idx: 0 },
            Op::ForgetTenantKeys { host: 1, tenant: 1 },
            Op::OpenVersionReader { cell_idx: 0, ver_idx: 0, on_host: 1 },
        ];
        out.push(tape::encode_schedule(&base_schedule(219, cfg, ops)));
    }

    // 11. ci-57fc4c23 / ci-cbda1dc1: exact decoded schedule that cancelled `Shard::evict`
    //     mid-`punch_hole` under `nvme_part_cache` + `tight_part_cache` + `nvme_latency`.
    //     `EvictGuard::drop` must call `cancel_punch` rather than `restore_punched` once
    //     `punch_hole` has started so end-of-schedule reopen equivalence stays in sync with disk.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.peers = false;
        cfg.part_cache = true;
        cfg.nvme_part_cache = true;
        cfg.tight_part_cache = true;
        cfg.compress_segments = true;
        cfg.defer_warm = true;
        cfg.inline_cleanup = true;
        cfg.initial_storage = Some(INITIAL_STORAGE_VERSIONS[0]);
        cfg.buggify = false;
        cfg.initial_bucket_faults = BucketFaultLevel::Light;
        cfg.nvme_latency = true;
        let ops = vec![
            Op::CreateCell {
                host: 2,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 4,
                salt: 51,
            },
            Op::GuestWriteCommit {
                cell_idx: 48,
                commit: SimCommit::Uploaded,
                size: WriteSize::LargeExtent,
                burst_len: 3,
                salt: 219,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 4,
                salt: 33,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 4,
                salt: 33,
            },
            Op::TakeCell { cell_idx: 100, target_host: 1, force_drop_wal: true },
            Op::BucketFault { level: BucketFaultLevel::Healthy },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 33,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 33,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 33,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 167,
            },
        ];
        out.push(tape::encode_schedule(&Schedule {
            madsim_seed: 126,
            buggify_salt: 0x1234,
            config: cfg,
            ops,
            verify_gc_quiet: false,
        }));
    }

    out
}

/// Seeds focused on versions, cross-host/cross-tenant forks, pinned `VersionReader`s, inline
/// cleanup, `cladefs-gc` collector passes (including dying collector), and `Kind::Sqlite`/`Memory`.
pub fn gc_forks_and_cleanup_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();

    // 1. SQLite cell + MakeVersion + pinned VersionReader + parent frees + DropVersion + GC +
    //    verify pinned reader intact + cross-tenant shared fork.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.inline_cleanup = true;
        cfg.tight_part_cache = true;
        let mut sched = base_schedule(
            301,
            cfg,
            vec![
                Op::CreateCell {
                    host: 1,
                    tenant: 0,
                    kind: SimCellKind::Sqlite,
                    fsync: SimFsync::Ordered,
                    ephemeral: false,
                    large_cap: false,
                    short_upload_interval: true,
                },
                Op::GuestWriteCommit {
                    cell_idx: 0,
                    commit: SimCommit::Uploaded,
                    size: WriteSize::Block4K,
                    burst_len: 2,
                    salt: 81,
                },
                Op::MakeVersion { cell_idx: 0, keep_last: 0 },
                Op::ShareVersion { cell_idx: 0, ver_idx: 0, shared: true },
                Op::WarmVersion { cell_idx: 0, ver_idx: 0, on_host: 2 },
                Op::OpenVersionReader { cell_idx: 0, ver_idx: 0, on_host: 2 },
                Op::ReadOnlyOpenVerify { cell_idx: 0, on_host: 3 },
                Op::TenantControl { host: 2, tenant: 1, grant: true },
                Op::ForkCell {
                    cell_idx: 0,
                    ver_idx: 0,
                    target_host: 2,
                    target_tenant: 0,
                    persistent: true,
                    fsync: SimFsync::Ordered,
                    warm: true,
                },
                Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Uploaded },
                Op::DropVersion { cell_idx: 0, ver_idx: 0 },
                Op::CollectPass { cell_idx: 0, one_cell: true, kill_midway: false },
                Op::VerifyCloseVersionReader { reader_idx: 0 },
                Op::ListVersions { cell_idx: 0, on_host: 3 },
                Op::GuestReadVerify { cell_idx: 1 },
                // Dedicated CLADEBLK Disk cell for `Cladefsd.ReadVersion` across hosts:
                // initializes block image + version on host 1, reads/verifies on host 2, hits the
                // warm reader cache on host 2, then drops the version and verifies immediate ENOENT.
                Op::CreateCell {
                    host: 1,
                    tenant: 0,
                    kind: SimCellKind::Disk,
                    fsync: SimFsync::Ordered,
                    ephemeral: false,
                    large_cap: false,
                    short_upload_interval: true,
                },
                Op::ReadVersion { cell_idx: 2, ver_idx: 0, on_host: 2 },
                Op::ReadVersion { cell_idx: 2, ver_idx: 0, on_host: 2 },
                Op::DropVersion { cell_idx: 2, ver_idx: 0 },
                Op::ReadVersion { cell_idx: 2, ver_idx: 0, on_host: 2 },
                Op::CollectPass { cell_idx: 2, one_cell: true, kill_midway: false },
            ],
        );
        sched.verify_gc_quiet = true;
        out.push(tape::encode_schedule(&sched));
    }

    // 2. Kind::Memory cell + LargeExtent + MakePublic + dying collector + ShredCell + ForgetTenantKeys.
    // By several seeds: the last check finds the public base where it was made one, unless it drains
    // that host first, whose disk goes then.
    for seed in [302, 310, 313, 314] {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.compress_segments = false;
        cfg.defer_warm = true;
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Memory,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: true,
                short_upload_interval: false,
            },
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::LargeExtent,
                burst_len: 1,
                salt: 91,
            },
            Op::MakePublic { cell_idx: 0 },
            Op::ResizeCell { cell_idx: 1, grow_steps: 2 },
            Op::PlaceCell { cell_idx: 1 },
            Op::StatCell { cell_idx: 1 },
            Op::CollectPass { cell_idx: 0, one_cell: false, kill_midway: true },
            Op::CollectPass { cell_idx: 0, one_cell: false, kill_midway: false },
            Op::ShredCell { cell_idx: 1 },
            Op::ForgetTenantKeys { host: 0, tenant: 1 },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    out.extend(left_public_copy_seeds());
    out.extend(ending_unanswered_seeds());

    // 3. ci-d20afa1e (`madsim_gc_forks_and_cleanup`): resizing a closed `CLADEBLK` disk cell
    //    under `BucketFault::BlackHole` must use async `BlockDevice` operations so MadSim never
    //    deadlocks inside `futures_executor::local_pool::block_on`.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.compress_segments = false;
        cfg.inline_cleanup = false;
        cfg.extra_rw_disks = 1;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::ReadVersion { cell_idx: 0, ver_idx: 0, on_host: 2 },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::ResizeCell { cell_idx: 0, grow_steps: 1 },
            Op::DeleteCell { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(308, cfg, ops)));
    }

    // 4. ci-57fc4c23 (`madsim_gc_forks_and_cleanup`): exact decoded schedule that shredded an
    //    open cell (halting it into `held.failed` with `EACCES`), followed by end-of-schedule
    //    reopen equivalence where the fresh shadow daemon also returns `EACCES`.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.peers = false;
        cfg.part_cache = false;
        cfg.compress_segments = false;
        cfg.defer_warm = true;
        cfg.inline_cleanup = false;
        cfg.initial_storage = Some(INITIAL_STORAGE_VERSIONS[0]);
        cfg.buggify = true;
        cfg.initial_bucket_faults = BucketFaultLevel::Heavy;
        cfg.nvme_latency = true;
        cfg.background_collector = true;
        let ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 0,
            },
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::ShredCell { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&Schedule {
            madsim_seed: 4_261_412_911,
            buggify_salt: 0x1dff,
            config: cfg,
            ops,
            verify_gc_quiet: false,
        }));
    }

    out
}

/// A persistent disk cell made on `host`, and committed to the bucket as cell `cell_idx`.
fn uploaded_cell(host: u8, cell_idx: u8) -> [Op; 2] {
    [
        Op::CreateCell {
            host,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestWriteCommit {
            cell_idx,
            commit: SimCommit::Uploaded,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 93 + cell_idx,
        },
    ]
}

/// Schedules that bring a cell back to a copy it left, a public base there still (board 19988): by
/// its manager, or by the last check, which finds its owner's disk lost. The latter by several
/// seeds: the last check may drain the host with that copy too, whose disk goes then.
fn left_public_copy_seeds() -> Vec<Vec<u8>> {
    let take = |target_host| Op::TakeCell { cell_idx: 0, target_host, force_drop_wal: false };
    let lost = Op::CrashHost { host: 3, lose_disk: true, restart_now: true };
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let by_last_check = [304, 320, 321, 322, 323, 324].map(|seed| (seed, [take(3), lost]));
    [(303, [take(2), take(1)])]
        .into_iter()
        .chain(by_last_check)
        .map(|(seed, moved)| {
            let mut ops = uploaded_cell(1, 0).to_vec();
            ops.push(Op::MakePublic { cell_idx: 0 });
            ops.extend(moved);
            tape::encode_schedule(&base_schedule(seed, cfg, ops))
        })
        .collect()
}

/// Schedules whose last calls delete cells, or shred them, the bucket out of reach: given up on by
/// their manager, and gone on with by their host, they land once the bucket is back, which is as
/// the last check begins.
fn ending_unanswered_seeds() -> Vec<Vec<u8>> {
    // All but one of the cells: a schedule ends not its last live one.
    let delete: fn(u8) -> Op = |cell_idx| Op::DeleteCell { cell_idx };
    let shred: fn(u8) -> Op = |cell_idx| Op::ShredCell { cell_idx };
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let ended = [(305, delete), (306, shred)].map(|(seed, end)| {
        let mut ops: Vec<Op> = (0..4).flat_map(|cell| uploaded_cell(1, cell)).collect();
        ops.push(Op::BucketFault { level: BucketFaultLevel::BlackHole });
        ops.extend((0..3).map(end));
        (seed, ops)
    });
    // One asked to move as it is deleted: neither its source nor its target has it in the end.
    let mut moving = [uploaded_cell(1, 0), uploaded_cell(1, 1)].concat();
    moving.extend([
        Op::BucketFault { level: BucketFaultLevel::BlackHole },
        Op::DeleteCell { cell_idx: 0 },
        Op::HandoverCell {
            cell_idx: 0,
            target_host: 2,
            action: HandoverAction::CommitWithoutPreCopy,
            with_others: false,
            beside: Beside::WAIT,
        },
    ]);
    ended
        .into_iter()
        .chain([(307, moving)])
        .map(|(seed, ops)| tape::encode_schedule(&base_schedule(seed, cfg, ops)))
        .collect()
}

/// Seeds covering real deployment configs (GCS regional/zonal, scoped site peers, multi-disk JBOD,
/// disk/memory governor pressure, zombies/stale managers/rival takes, reopen equivalence).
pub fn core_and_config_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();

    // 1. GCS Regional + scoped site SetScopedPeers + multi-disk JBOD + DiskGovernance +
    //    GovernorPressure + CheckReopenEquivalence.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.bucket = BucketBackend::GcsRegional;
        cfg.scoped_site = true;
        cfg.nvme_part_cache = true;
        cfg.extra_rw_disks = 2;
        cfg.more_cache_shards = 1;
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::SetPeers { host: 0, peer_mask: 0b11 },
            Op::DiskGovernance { host: 0, action: DiskGovAction::ListOnly },
            Op::DiskGovernance { host: 0, action: DiskGovAction::SetDrain },
            Op::DiskGovernance { host: 0, action: DiskGovAction::SetReadWrite },
            Op::GovernorPressure { host: 0, action: PressureAction::TightMemory { mib: 24 } },
            Op::GovernorPressure { host: 0, action: PressureAction::ShrinkMemory },
            Op::GovernorPressure { host: 0, action: PressureAction::WeightsAndInFlight },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 101,
            },
            Op::GovernorPressure { host: 0, action: PressureAction::LiftAll },
            Op::NetworkFault { kind: NetFaultKind::CutFromGcs { host: 0 } },
            Op::NetworkFault { kind: NetFaultKind::Heal },
            Op::CheckReopenEquivalence { host: 0 },
            Op::GuestReadVerify { cell_idx: 0 },
            // Left to the end, where the final check reads it.
            Op::MakeVersion { cell_idx: 0, keep_last: 2 },
        ];
        out.push(tape::encode_schedule(&base_schedule(401, cfg, ops)));
    }

    // 2. GCS Zonal + PauseHost (zombie) + RivalTake + StaleManagerAsk + DropCell + DeleteCell.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 3;
        cfg.bucket = BucketBackend::GcsZonal;
        let ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 111,
            },
            Op::PauseHost { host: 0, millis: 100 },
            Op::RivalTake { cell_idx: 0, rival_host: 1 },
            Op::StaleManagerAsk {
                cell_idx: 0,
                host: 0,
                ask: StaleAsk::TakeBackOldToken,
                pause: false,
            },
            Op::DropCell { cell_idx: 0 },
            Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: false },
            Op::DeleteCell { cell_idx: 1 },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(402, cfg, ops)));
    }

    // 3. InMemorySpaced (GCS 1s same-key rewrite spacing) + TenantControl Revoke + InspectHost.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.bucket = BucketBackend::InMemorySpaced;
        let ops = vec![
            Op::TenantControl { host: 0, tenant: 1, grant: true },
            Op::CreateCell {
                host: 0,
                tenant: 1,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 121,
            },
            Op::InspectHost { host: 0 },
            Op::TenantControl { host: 0, tenant: 1, grant: false },
        ];
        out.push(tape::encode_schedule(&base_schedule(403, cfg, ops)));
    }

    // 4. A host's disk failing calls and cut mid-syscall under commits at both levels, the bucket
    //    whole; then a fresh daemon held against the live one, a lossy network, and a one-cell pass.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 2;
        cfg.nvme_latency = true;
        // Its holds alone can take the first create past its deadline, and every op after with it.
        cfg.buggify = false;
        let write = |commit, burst_len, salt| Op::GuestWriteCommit {
            cell_idx: 0,
            commit,
            size: WriteSize::Block4K,
            burst_len,
            salt,
        };
        let mut ops = vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: true,
            },
            write(SimCommit::Uploaded, 2, 131),
            Op::DiskFault { io_faults: true, nvme_latency: true, crash_cut: true },
        ];
        // Enough system calls that some fail whatever the draws, which any change of the daemon's
        // shifts: as many as a tape holds. A cut is not as sure: a cell a failure stopped commits
        // nothing more for one to land in, until taken again (the next schedule's are).
        for salt in 0..9 {
            ops.push(write(SimCommit::Ordered, 2, 140 + salt));
            ops.push(write(SimCommit::Uploaded, 2, 160 + salt));
            ops.push(Op::TakeCell { cell_idx: 0, target_host: 1, force_drop_wal: false });
        }
        ops.extend([
            Op::DiskFault { io_faults: false, nvme_latency: true, crash_cut: false },
            Op::TakeCell { cell_idx: 0, target_host: 1, force_drop_wal: false },
            Op::GuestOpen { cell_idx: 0 },
            write(SimCommit::Uploaded, 2, 180),
            Op::CheckReopenEquivalence { host: 1 },
            Op::NetworkFault { kind: NetFaultKind::Lossy { rate_pct: 5, latency_ms: 10 } },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::NetworkFault { kind: NetFaultKind::Heal },
            Op::CollectPass { cell_idx: 0, one_cell: true, kill_midway: false },
        ]);
        let mut sched = base_schedule(404, cfg, ops);
        sched.verify_gc_quiet = true;
        out.push(tape::encode_schedule(&sched));
    }

    // 5. Commits cut mid-syscall with no call failing: each goes on to its end but for a cut, so that
    //    hundreds of calls run under them, and the few cuts there may be land whatever the draws.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 1;
        cfg.buggify = false;
        let write = |commit, burst_len, salt| Op::GuestWriteCommit {
            cell_idx: 0,
            commit,
            size: WriteSize::Block4K,
            burst_len,
            salt,
        };
        let mut ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: true,
            },
            write(SimCommit::Uploaded, 1, 190),
            Op::DiskFault { io_faults: false, nvme_latency: false, crash_cut: true },
        ];
        for salt in 0..12 {
            ops.push(write(SimCommit::Ordered, 2, 191 + salt));
            ops.push(write(SimCommit::Uploaded, 2, 191 + salt));
            ops.push(Op::TakeCell { cell_idx: 0, target_host: 0, force_drop_wal: false });
        }
        out.push(tape::encode_schedule(&base_schedule(406, cfg, ops)));
    }

    // 6. A fresh daemon held against one whose memory took what a fresh one reads back: extents
    //    freed in a cell open all along, and objects evicted from a cache too small for them.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.host_count = 1;
        cfg.tight_part_cache = true;
        cfg.buggify = false;
        let write = |size, salt| Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Uploaded,
            size,
            burst_len: 2,
            salt,
        };
        let mut ops = vec![
            Op::CreateCell {
                host: 0,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
        ];
        ops.extend((0..4).map(|salt| write(WriteSize::MultiPart96K, 170 + salt)));
        ops.extend([
            write(WriteSize::Block4K, 180),
            Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Uploaded },
            Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Uploaded },
            Op::CheckReopenEquivalence { host: 0 },
            Op::GuestReadVerify { cell_idx: 0 },
        ]);
        out.push(tape::encode_schedule(&base_schedule(405, cfg, ops)));
    }

    out
}

/// Canonical 6-byte encoded `Op` templates fed into `FuzzConfig::dictionary` so guided
/// `RecordMutOp::AppendDict` mutations inject structurally valid high-signal distributed
/// operations (e.g. `LargeExtent` commits, `GuestFreeCommit`, `BucketFault::BlackHole`,
/// `DrainHost`, `CrashHost { lose_disk: true }`, `TakeCell`, `ForkCell`, `HandoverCell`)
/// instead of burning iterations on random unmapped bytes.
pub fn op_dictionary() -> Vec<Vec<u8>> {
    let ops = [
        // Cell creation across modes
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Wal,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: true,
            large_cap: false,
            short_upload_interval: false,
        },
        // Guest I/O across sizes & durability barriers (including LargeExtent & GuestFreeCommit)
        Op::GuestOpen { cell_idx: 0 },
        Op::GuestClose { cell_idx: 0 },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Uploaded,
            size: WriteSize::Block4K,
            burst_len: 1,
            salt: 1,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 2,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::MultiPart96K,
            burst_len: 1,
            salt: 3,
        },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::LargeExtent,
            burst_len: 1,
            salt: 4,
        },
        Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Ordered },
        Op::GuestFreeCommit { cell_idx: 0, commit: SimCommit::Uploaded },
        Op::GuestReadVerify { cell_idx: 0 },
        Op::SyncCell { cell_idx: 0 },
        // Bucket, network, and host faults + Peer WAL drains/recovery (`pick_host` maps 1..=N
        // directly to host1..=hostN, so explicit 1, 2, 3 target writer, backup, and 3rd peer).
        Op::BucketFault { level: BucketFaultLevel::BlackHole },
        Op::BucketFault { level: BucketFaultLevel::Heavy },
        Op::BucketFault { level: BucketFaultLevel::Healthy },
        Op::CrashHost { host: 1, lose_disk: true, restart_now: false },
        Op::CrashHost { host: 1, lose_disk: false, restart_now: false },
        Op::CrashHost { host: 2, lose_disk: true, restart_now: false },
        Op::CrashHost { host: 2, lose_disk: false, restart_now: false },
        Op::CrashHost { host: 3, lose_disk: true, restart_now: false },
        Op::RestartHost { host: 1 },
        Op::RestartHost { host: 2 },
        Op::DrainHost { host: 2, restart_after: false, lose_disk: true },
        Op::DrainHost { host: 3, restart_after: false, lose_disk: false },
        Op::DeclareWalLost { cell_idx: 0 },
        Op::TakeCell { cell_idx: 0, target_host: 1, force_drop_wal: false },
        Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: false },
        Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
        Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: true },
        Op::RivalTake { cell_idx: 0, rival_host: 2 },
        Op::AdvanceTime { millis: 500 },
        Op::AdvanceTime { millis: 1500 },
        Op::RatchetBucket,
        // Versions, forks, GC, ephemeral, handover
        Op::MakeVersion { cell_idx: 0, keep_last: 2 },
        Op::ForkCell {
            cell_idx: 0,
            ver_idx: 0,
            target_host: 2,
            target_tenant: 0,
            persistent: true,
            fsync: SimFsync::Wal,
            warm: false,
        },
        Op::CollectPass { cell_idx: 0, one_cell: false, kill_midway: false },
        Op::CollectPass { cell_idx: 0, one_cell: true, kill_midway: false },
        Op::CheckReopenEquivalence { host: 1 },
        Op::CheckReopenEquivalence { host: 2 },
        moved(0, 2, HandoverAction::PreCopyAndLeave),
        moved(0, 2, HandoverAction::CommitWithoutPreCopy),
        moved(0, 2, HandoverAction::PreCopyAndCommit),
        Op::NetworkFault { kind: NetFaultKind::CutHost { host: 1 } },
        Op::NetworkFault { kind: NetFaultKind::Lossy { rate_pct: 5, latency_ms: 10 } },
        Op::NetworkFault { kind: NetFaultKind::Heal },
        // Disks
        Op::DiskFault { io_faults: true, nvme_latency: false, crash_cut: false },
        Op::DiskFault { io_faults: false, nvme_latency: false, crash_cut: true },
        Op::DiskFault { io_faults: false, nvme_latency: false, crash_cut: false },
    ];
    ops.into_iter().map(|op| tape::encode_op(op).to_vec()).collect()
}
