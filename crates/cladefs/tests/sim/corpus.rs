// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Programmatic seed corpus for the unified coverage-guided MadSim simulator.
//!
//! Each seed is authored in readable Rust [`Schedule`]s and encoded into the canonical fixed-width
//! byte tape (`tape::encode_schedule`) so the coverage-guided fuzzer starts from deep, valid,
//! multi-subsystem protocol states (Peer WAL, ephemeral migration/promotion, persistent handover,
//! versions/forks/pinned `VersionReader`s/GC, multi-tenant, GCS regional/zonal, a
//! bucket an older build left, multi-disk JBOD, zombies/stale managers, reopen equivalence) on iteration 0.

use super::config::{BucketFaultLevel, ClusterConfig};
use super::coverage_guards::{
    BucketBackend, INITIAL_STORAGE_VERSIONS, RATCHET_POLICIES, SimCellKind, SimCommit, SimFsync,
};
use super::ops::{
    DiskGovAction, HandoverAction, NetFaultKind, Op, PressureAction, Schedule, StaleAsk, WriteSize,
};
use super::tape;
use cladefs_core::config::RatchetPolicy;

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

/// Schedules that reach, a few of them each, what only a `buggify!` site has happen: on in about a
/// seed in five, it then fires in one try in five. [`super::replay_corpus_and_report`] runs them,
/// enough that no change of the code leaves none; the fuzzers, whom so many alike would only slow,
/// start from [`all_seeds`].
pub fn rare_seeds() -> Vec<Vec<u8>> {
    const TRIES: u64 = 40;
    // Hand-overs that the target took and never said so, and no asking again settles: its source has
    // restarted; its target has lost its disk since; or had lost it before, and took the cell in the
    // name of the host it was (board 19633), its source restarted too.
    let (source, target) = (crashed(1, false), crashed(2, true));
    let mut kinds =
        vec![hand_overs(None, source), hand_overs(None, target), hand_overs(Some(target), source)];
    // Promotions cut short past the point where they can be given up: no host opens the cell until
    // its manager asks for the promotion again.
    let promote = |cell_idx| Op::PromoteEphemeral { cell_idx };
    kinds.push(ephemeral_cells().chain(EPHEMERAL_CELLS.map(promote)).collect());
    let tries = (1000..).zip(kinds.iter().cycle().take(kinds.len() * TRIES as usize));
    let schedule = |(seed, ops): (u64, &Vec<Op>)| {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        tape::encode_schedule(&base_schedule(seed, cfg, ops.clone()))
    };
    tries.map(schedule).collect()
}

/// The cells of [`ephemeral_cells`], by index.
const EPHEMERAL_CELLS: std::ops::Range<u8> = 0..6;

/// Makes ephemeral cells on host 1, each with a commit.
fn ephemeral_cells() -> impl Iterator<Item = Op> {
    EPHEMERAL_CELLS.flat_map(|cell_idx| {
        [
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Ordered,
                ephemeral: true,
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

/// Migrates [`ephemeral_cells`] to host 2 and, after `before`, hands them over; then `end`.
fn hand_overs(before: Option<Op>, end: Op) -> Vec<Op> {
    let mut ops: Vec<Op> = ephemeral_cells().collect();
    ops.extend(EPHEMERAL_CELLS.map(|cell_idx| Op::MigrateEphemeral { cell_idx, target_host: 2 }));
    ops.extend(before);
    ops.extend(EPHEMERAL_CELLS.map(|cell_idx| Op::HandOverEphemeral { cell_idx }));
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
            Op::DrainHost { host: 2, restart_after: true },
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
    //    by an operator while they refuse to; then written, by them and after a crash. A cell is
    //    made before the operator's raise, where the hosts serve by then, and after it. No operator
    //    raises it for hosts that are to: they would hide hosts that can't.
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

    out.extend(far_behind_bucket_seeds());
    out.extend(model_bookkeeping_seeds());
    out.extend(uploaded_extent_freed_seeds());
    out.extend(aimed_seeds().into_iter().map(|aimed| aimed.tape));
    out.push(busy_owner_of_dead_backup_seed());
    out
}

/// A cell whose backup died with commits the bucket lacks, its owner still at a take that its caller
/// gave up on: healed, the owner refuses the next for that take's sake, not for the Peer WAL's, and
/// its head names the dead backup all the same (board 20041).
fn busy_owner_of_dead_backup_seed() -> Vec<u8> {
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
    tape::encode_schedule(&base_schedule(130, cfg, ops))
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

    [
        base_schedule(0, quiet, settled_after_forced_take),
        base_schedule(0, quiet, settled_after_backup_crash),
        base_schedule(0x1900_0065, buggified, forced_take_lands_late),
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

/// The schedules that [`super::replay_corpus_and_report`] holds to what they are for.
pub fn aimed_seeds() -> Vec<Aimed> {
    let mut out = left_log_seeds();
    out.extend(unanswered_forced_take_seeds());
    out.extend(refused_forced_take_seeds());
    out.extend(peer_wal_gone_seeds());
    out.extend(hand_over_received_again_seeds());
    out.extend(rebooted_daemon_seeds());
    out.extend(late_version_seeds());
    out
}

/// A version told made, dropped by a making asked for before it, which gave no answer and landed
/// after it (board 20058): the bucket is out while that one is asked for, and it keeps one alone.
fn late_version_seeds() -> Vec<Aimed> {
    use BucketBackend::{GcsZonal, InMemory};
    // Each has the first making wait long enough, once the bucket is back, for the other to land.
    [(InMemory, 0), (InMemory, 3), (GcsZonal, 0)]
        .map(|(bucket, seed)| Aimed {
            tape: late_version(bucket, seed),
            reaches: &["told_version_dropped_late"],
        })
        .into()
}

fn late_version(bucket: BucketBackend, seed: u64) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    (cfg.ephemeral, cfg.buggify, cfg.bucket) = (false, false, bucket);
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
    // Has the copy its target left dropped, and the cell left where it is.
    let drop_left =
        Op::HandoverCell { cell_idx: 0, target_host: 1, action: HandoverAction::PreCopyAndCancel };
    let hand_over =
        Op::HandoverCell { cell_idx: 0, target_host: 2, action: HandoverAction::PreCopyAndCommit };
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
            let tape = tape::encode_schedule(&base_schedule(0, quiet, ops));
            out.push(Aimed { tape, reaches });
        }
    }
    out
}

/// A take told to drop the Peer WAL whose host dies of a crash cut, before it answers and at any
/// point of it (board 20040): the WAL may be gone, though nobody was told so.
fn unanswered_forced_take_seeds() -> Vec<Aimed> {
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
    // Each cuts the take short past its change of the head.
    let seeds = [59, 97, 202, 207, 270, 315].into_iter();
    seeds
        .map(|seed| Aimed {
            tape: tape::encode_schedule(&base_schedule(seed, cfg, ops.clone())),
            reaches: &["wal_dropped_by_a_dying_daemon"],
        })
        .collect()
}

/// A take told to drop the Peer WAL, refused as its host's disk fails: before it changes the head,
/// which leaves the WAL and all it was told, or after. With the bucket out too, it is the first, and
/// what the bucket holds tells so, whichever it is.
fn refused_forced_take_seeds() -> Vec<Aimed> {
    let (kept, dropped): (&[_], &[_]) =
        (&["wal_kept_by_a_refused_drop"], &["wal_dropped_by_a_refused_take"]);
    use BucketBackend::{GcsRegional, GcsZonal, InMemory};
    use BucketFaultLevel::{BlackHole, Healthy};
    let outcomes = [
        (InMemory, Healthy, 0, dropped),
        (InMemory, Healthy, 1, kept),
        (GcsRegional, BlackHole, 0, kept),
        (GcsZonal, BlackHole, 9, kept),
    ];
    let aimed = |(bucket, level, seed, reaches)| Aimed {
        tape: refused_forced_take(bucket, level, seed),
        reaches,
    };
    outcomes.into_iter().map(aimed).collect()
}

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
    vec![
        Aimed {
            tape: peer_wal_dropped_by_a_refused_take(3),
            reaches: &["wal_dropped_by_a_refused_take", "settled_by_a_sync"],
        },
        Aimed {
            tape: peer_wal_declared_lost(0),
            reaches: &["wal_declared_lost", "settled_by_a_sync"],
        },
    ]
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

/// A hand-over whose target received it unanswering, and is asked again once its source's disk is
/// lost: it has the log it was handed all the same, so what another host reads and syncs is not for
/// good.
fn hand_over_received_again_seeds() -> Vec<Aimed> {
    let reaches = &["handover_received_again", "synced_beside_a_left_log"];
    [2, 17].map(|seed| Aimed { tape: hand_over_received_again(seed), reaches }).into()
}

fn hand_over_received_again(seed: u64) -> Vec<u8> {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let cuts = |crash_cut| Op::DiskFault { io_faults: false, nvme_latency: true, crash_cut };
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
        cuts(true),
        Op::HandoverCell { cell_idx: 0, target_host: 2, action: HandoverAction::PreCopyAndCommit },
        cuts(false),
        Op::CrashHost { host: 1, lose_disk: true, restart_now: true },
        Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
        Op::GuestReadVerify { cell_idx: 0 },
        Op::SyncCell { cell_idx: 0 },
    ];
    tape::encode_schedule(&base_schedule(seed, cfg, ops))
}

/// A sync and a version's making told done by a daemon started since the last step, its host dead of
/// a crash cut as they were asked (board 20040): it uploaded what the crash left, not what the
/// daemon before it was told.
fn rebooted_daemon_seeds() -> Vec<Aimed> {
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    let write =
        |commit, size| Op::GuestWriteCommit { cell_idx: 0, commit, size, burst_len: 1, salt: 7 };
    let schedule = |asked, seed, reaches| {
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
        Aimed { tape: tape::encode_schedule(&base_schedule(seed, cfg, ops)), reaches }
    };
    let sync = Op::SyncCell { cell_idx: 0 };
    let version = Op::MakeVersion { cell_idx: 0, keep_last: 0 };
    let (synced, made): (&[_], &[_]) =
        (&["synced_since_a_reboot"], &["version_made_since_a_reboot"]);
    // Each kills the host as it is asked, and has it up again within the step.
    let seeds = [95, 201, 357].into_iter();
    seeds.flat_map(|seed| [schedule(sync, seed, synced), schedule(version, seed, made)]).collect()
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

/// Seeds focused on ephemeral live migration, promotion, aborts, decommission, and persistent cell
/// handover (pre-copy / cancel / quiesce / receive / abort).
pub fn ephemeral_and_handover_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();

    // 1. Ephemeral create -> write -> live migrate -> handover -> prepare promotion -> promote -> take!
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
            Op::MigrateEphemeral { cell_idx: 0, target_host: 1 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 52,
            },
            Op::HandOverEphemeral { cell_idx: 0 },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::PrepareEphemeralPromotion { cell_idx: 0 },
            Op::PromoteEphemeral { cell_idx: 0 },
            Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: false },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(201, cfg, ops)));
    }

    // 2. Ephemeral migration abort + promotion abort + disk wipe + DecommissionHost.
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
            Op::MigrateEphemeral { cell_idx: 0, target_host: 1 },
            Op::AbortEphemeralMigration { cell_idx: 0, try_handover_first: false },
            Op::PrepareEphemeralPromotion { cell_idx: 0 },
            Op::AbortEphemeralPromotion { cell_idx: 0 },
            Op::CrashHost { host: 0, lose_disk: true, restart_now: true },
            Op::DecommissionHost { inc_idx: 0 },
            Op::InspectHost { host: 1 },
        ];
        out.push(tape::encode_schedule(&base_schedule(202, cfg, ops)));
    }

    // 2b. An ephemeral migration whose caller gives up while the bucket is out of reach, and which
    //     its source begins all the same once it is back (board 19956).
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
            Op::MigrateEphemeral { cell_idx: 0, target_host: 1 },
        ];
        out.push(tape::encode_schedule(&base_schedule(204, cfg, ops)));
    }

    // 2c. A migration forgotten by its source's restart, its hand-over refused, then one to another
    //     host, whose start is answered or, the bucket out of reach, is not. A hand-over from then
    //     on is to the second's target, whose disk or the first's may be lost since.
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
            Op::MigrateEphemeral { cell_idx: 0, target_host: 1 },
            crashed(3, false),
            Op::HandOverEphemeral { cell_idx: 0 },
        ];
        if !answered {
            ops.push(Op::BucketFault { level: BucketFaultLevel::BlackHole });
        }
        ops.push(Op::MigrateEphemeral { cell_idx: 0, target_host: 2 });
        ops.extend(lost.map(|host| crashed(host, true)));
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
    }

    // 2d. A hand-over whose target is cut off from its source, which restarts: the head is left
    //     reserved for a hand-over nobody can ask for again (board 19639).
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        cfg.buggify = false;
        let cut_off = Op::NetworkFault { kind: NetFaultKind::Shifting { host_a: 1, host_b: 2 } };
        let ops = hand_overs(Some(cut_off), crashed(1, false));
        out.push(tape::encode_schedule(&base_schedule(219, cfg, ops)));
    }

    // 2e. A promotion that lands beside a hand-over of unknown outcome: its target down, the
    //     migration was given up all the same, and the promotion, asked for as the bucket is out of
    //     reach, goes on once it answers again, its caller gone.
    {
        let mut cfg = ClusterConfig::standard_3host();
        cfg.ephemeral = true;
        cfg.buggify = false;
        let ops = vec![
            Op::CreateCell {
                host: 1,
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
                salt: 82,
            },
            Op::MigrateEphemeral { cell_idx: 0, target_host: 2 },
            Op::CrashHost { host: 2, lose_disk: false, restart_now: false },
            Op::AbortEphemeralMigration { cell_idx: 0, try_handover_first: true },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::PromoteEphemeral { cell_idx: 0 },
            // Out of reach for so long that the promotion is at it still as the hand-over settles.
            Op::AdvanceTime { millis: 5000 },
        ];
        out.push(tape::encode_schedule(&base_schedule(220, cfg, ops)));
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
            Op::HandoverCell {
                cell_idx: 0,
                target_host: 1,
                action: HandoverAction::PreCopyAndCancel,
            },
            Op::HandoverCell { cell_idx: 0, target_host: 1, action: HandoverAction::StartAndAbort },
            Op::HandoverCell {
                cell_idx: 0,
                target_host: 1,
                action: HandoverAction::PreCopyAndCommit,
            },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::HandoverCell {
                cell_idx: 0,
                target_host: 2,
                action: HandoverAction::CommitWithoutPreCopy,
            },
            Op::GuestReadVerify { cell_idx: 0 },
        ];
        out.push(tape::encode_schedule(&base_schedule(203, cfg, ops)));
    }

    // 3b. Hand-overs that began and can't be received, their target cut off from their source, and
    //     whose cells are dropped from the source meanwhile, its disk failing some of the drops
    //     partway: aborted in the end, they leave those cells in doubt (board 19981). About a drop in
    //     ten fails so: enough of them that no change of timing leaves none.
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
        }));
        ops.push(Op::DiskFault { io_faults: true, nvme_latency: false, crash_cut: false });
        ops.extend(cells.map(|cell_idx| Op::DropCell { cell_idx }));
        out.push(tape::encode_schedule(&base_schedule(seed, cfg, ops)));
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
            ],
        );
        sched.verify_gc_quiet = true;
        out.push(tape::encode_schedule(&sched));
    }

    // 2. Kind::Memory cell + LargeExtent + MakePublic + dying collector + ShredCell + ForgetTenantKeys.
    {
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
        out.push(tape::encode_schedule(&base_schedule(302, cfg, ops)));
    }

    out.extend(left_public_copy_seeds());
    out.extend(ending_unanswered_seeds());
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
/// its manager, or by the last check, which finds its owner's disk lost.
fn left_public_copy_seeds() -> Vec<Vec<u8>> {
    let take = |target_host| Op::TakeCell { cell_idx: 0, target_host, force_drop_wal: false };
    let lost = Op::CrashHost { host: 3, lose_disk: true, restart_now: true };
    let mut cfg = ClusterConfig::standard_3host();
    cfg.buggify = false;
    [(303, [take(2), take(1)]), (304, [take(3), lost])]
        .map(|(seed, moved)| {
            let mut ops = uploaded_cell(1, 0).to_vec();
            ops.push(Op::MakePublic { cell_idx: 0 });
            ops.extend(moved);
            tape::encode_schedule(&base_schedule(seed, cfg, ops))
        })
        .to_vec()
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
    [(305, delete), (306, shred)]
        .map(|(seed, end)| {
            let mut ops: Vec<Op> = (0..4).flat_map(|cell| uploaded_cell(1, cell)).collect();
            ops.push(Op::BucketFault { level: BucketFaultLevel::BlackHole });
            ops.extend((0..3).map(end));
            tape::encode_schedule(&base_schedule(seed, cfg, ops))
        })
        .to_vec()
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
            ops.push(write(SimCommit::Ordered, 6, 140 + salt));
            ops.push(write(SimCommit::Uploaded, 6, 160 + salt));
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
            ops.push(write(SimCommit::Ordered, 6, 191 + salt));
            ops.push(write(SimCommit::Uploaded, 6, 191 + salt));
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
/// `DrainHost`, `CrashHost { lose_disk: true }`, `TakeCell`, `ForkCell`, `MigrateEphemeral`)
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
        Op::DrainHost { host: 2, restart_after: false },
        Op::DrainHost { host: 3, restart_after: false },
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
        Op::MigrateEphemeral { cell_idx: 0, target_host: 2 },
        Op::HandOverEphemeral { cell_idx: 0 },
        Op::PrepareEphemeralPromotion { cell_idx: 0 },
        Op::PromoteEphemeral { cell_idx: 0 },
        Op::HandoverCell { cell_idx: 0, target_host: 2, action: HandoverAction::PreCopyAndCommit },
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
