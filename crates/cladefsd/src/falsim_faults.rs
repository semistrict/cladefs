// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Bridges safe existing `fail::fail_point!` sites across the workspace into Falsim's
//! `/dev/falsim-cov` BUGGIFY scheduler perturbation layer (board 15731).
//!
//! Because `fail 0.5.1`'s `cfg_callback` runs a `Fn()` side-effect and returns `None` (continuing
//! normal execution without early return, panic, or pause), registering BUGGIFY-gated
//! `std::thread::yield_now()` callbacks turns dozens of existing protocol checkpoints into
//! deterministic scheduling perturbation seams under `falsim cluster explore --config=falsim-sancov`.
//!
//! Excluded intentionally:
//! - custom-argument / dynamic-name failpoints (`wal::start`, `cladefsd::most_answer`,
//!   `peers::formats`, `cladefsd::service::*`, server version errno hooks)
//! - startup / diagnostic / panic-only failpoints (`cladefsd::bound`, `cladefsd::http::route`,
//!   `cladefsd::pprof::profile`, `cladefsd::health_reporter_gone`)
//! - crate-local error failpoints already bridged directly to real error returns in
//!   `bucket_cell::failpoint!` and `local_cell::upload::failing!`.

/// Safe existing `fail::fail_point!` sites bridged to Falsim BUGGIFY `std::thread::yield_now()`
/// callbacks.
#[cfg(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))]
const SAFE_YIELD_FAILPOINTS: &[&str] = &[
    // local_cell (18)
    "pages::closed",
    "dir::renaming",
    "dir::claim_waits",
    "cell::looking_ahead",
    "cell::closing",
    "version::committed",
    "relocate::write",
    "segments::making_durable",
    "segments::framing",
    "framing::spawn_packer",
    "framing::packing_ahead",
    "delete::cell",
    "local_cell::sync_parent_after_rmdir",
    "deferral::settle",
    "upload::stopped",
    "upload::turn",
    "upload::checkpointing",
    "upload::relocating",
    // bucket_cell non-macro sites (5)
    "direct::bypass",
    "local::update_checked",
    "local::update_held",
    // cladefs_core (10)
    "open_cell::closing",
    "fork::uploaded",
    "fork::recorded",
    "fork::made",
    "delete::elsewhere",
    "extents::public_cells",
    "cell_dir::inherit_public",
    "slabs::memory_object",
    "collect::pass",
    // cladefs_wire (1)
    "client::requests_failed",
    // cladefsd (3)
    "cladefsd::import",
    "cladefsd::fork_uploaded",
    "cladefsd::forked",
];

/// Installs Falsim BUGGIFY scheduling-perturbation callbacks on safe existing `fail_point!`
/// sites. Zero-cost no-op outside `--config=falsim-sancov` Linux daemon builds (including all
/// production builds and unit/madsim tests).
#[cfg(not(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing")))))]
#[inline(always)]
pub fn install() {}

/// Installs Falsim BUGGIFY scheduling-perturbation callbacks on safe existing `fail_point!`
/// sites once per process when `fail` is built with its `failpoints` feature
/// (`--//tools/bazel:failpoints=true` in Bazel or `--features failpoints` in Cargo).
///
/// Any failpoint already explicitly configured via `FAILPOINTS` or `CLADEFS_FAULT_SEED` is left
/// untouched.
#[cfg(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))]
pub fn install() {
    if !fail::has_failpoints() {
        return;
    }
    // The fault handler is installed once per process.
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let existing: std::collections::HashSet<String> =
            fail::list().into_iter().map(|(name, _)| name).collect();
        let mut registered = 0usize;
        for &name in SAFE_YIELD_FAILPOINTS {
            if existing.contains(name) {
                continue;
            }
            if let Err(err) = fail::cfg_callback(name, move || {
                bucket_cell::buggify::maybe_yield_sync(name);
            }) {
                log::warn!("cladefsd: falsim_faults failed to bridge failpoint {name}: {err}");
            } else {
                registered += 1;
            }
        }
        log::info!(
            "cladefsd: falsim_faults bridged {registered}/{} failpoints to Falsim BUGGIFY",
            SAFE_YIELD_FAILPOINTS.len()
        );
    });
}

/// Lowers how much of a cell a backup peer holds to `CLADEFSD_FALSIM_WAL_RECOVERY_LIMIT` bytes, if
/// the guest sets it: a commit waits for room on its peer only once the peer holds 1 GiB of the
/// cell, more than a guest's disk. No other build reads it.
#[cfg(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))]
pub(crate) fn lower_recovery_limit(daemon: &crate::daemon::Daemon) -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};

    const LIMIT: &str = "CLADEFSD_FALSIM_WAL_RECOVERY_LIMIT";
    let limit = match std::env::var(LIMIT) {
        Err(std::env::VarError::NotPresent) => return Ok(()),
        limit => limit.context(LIMIT)?,
    };
    let bytes: u64 =
        limit.parse().with_context(|| format!("{LIMIT} is a number of bytes, not {limit:?}"))?;
    // The least that any storage version allows, so that this only lowers it.
    let most = local_cell::peer_wal::MAX_RECOVERY_BYTES_AT_ONCE;
    ensure!((1..=most).contains(&bytes), "{LIMIT} must be from 1 to {most}, got {bytes}");
    daemon.set_recovery_limit_for_test(bytes);
    Ok(())
}
