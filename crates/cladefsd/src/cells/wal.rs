// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Syncing cells, Peer WAL orphan recovery opening, and handover pre-copy pins.

use super::*;

/// Final local barrier while the VM is paused: the epoch of the last commit of the cell at `path`, now
/// local, and its writer's, which a hand-over of it names.
pub(crate) async fn quiesce_handover(
    daemon: &Arc<Daemon>,
    path: &Path,
    token: u64,
) -> Result<(u64, u64), Errno> {
    let writer = daemon.table.writer(&cell_dir_key(path)).filter(|writer| !writer.going());
    let writer = writer.ok_or(Errno::ENOENT)?;
    let live = Arc::clone(writer.cell().ok_or(Errno::ENOENT)?.live());
    if !matches!(live.kind(), Some(Kind::Disk | Kind::Sqlite))
        || live.is_ephemeral()
        || placement_token_on(daemon, path)? != token
    {
        return Err(Errno::ESTALE);
    }
    writer.drain_pending().await?;
    let committed = live.make_local().await?;
    let writer_epoch = live.writer_epoch().ok_or(Errno::EAGAIN)?;
    Ok((committed, writer_epoch))
}

/// Waits until every commit of the cell at `path` on `daemon` so far is in the daemon's bucket, the
/// cell let go meanwhile. Its Peer WAL stays attached: detaching it under a live writer would end
/// fast replication, and could drop commits its peer took since (review #1540 #6487).
pub(crate) async fn sync(daemon: &Arc<Daemon>, path: PathBuf) -> Result<(), CellError> {
    let open_cell = open_to_work(daemon, &path).await?;
    let live = Arc::clone(open_cell.live());
    let local = live.make_local().await;
    release(open_cell).await;
    let uploaded = cladefs_core::caller::until_gone(live.uploaded(local?)).await;
    // Channel loss is returned as a connection failure.
    Ok(uploaded.ok_or(Errno::ECONNABORTED)??)
}

/// Opens an orphaned Peer WAL cell in a scratch directory strictly guarded by `still`
/// (`Still::Peer { peer, epoch }`) so the backup peer can self-drain the un-uploaded tail to
/// object storage and clear `<C>head.wal_peer = None` without ever fencing a replacement writer.
pub(crate) async fn open_orphan_peer_wal(
    daemon: &Arc<Daemon>,
    scratch: &Path,
    cell: CellId,
    kind: Kind,
    token: u64,
    still: bucket_cell::head::Still,
    holder: u64,
) -> Result<OpenCell, CellError> {
    let keeping = local_cell::upload::Options {
        token,
        fsync: bucket_cell::layout::Fsync::Ordered,
        still,
        holder: Some(holder),
        ..keeping_for(daemon)?
    };
    here(daemon, keeping)
        .create_kind(scratch, 1 << 30, CellOf::Taken(cell), kind)
        .await
        .map_err(|err| error_of(format_args!("orphan-draining peer WAL cell {cell}"), err))
}

/// What a round of copying a cell's directory ahead of its move is of.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PreCopied {
    /// A persistent cell, at its placement's token, and its writer's epoch.
    Persistent { token: u64, epoch: u64 },
    /// An ephemeral one.
    Ephemeral,
}

impl PreCopied {
    /// Whether a cell of `kind` is of a kind that moves so.
    fn moves(self, kind: Option<Kind>) -> bool {
        match self {
            Self::Persistent { .. } => matches!(kind, Some(Kind::Disk | Kind::Sqlite)),
            Self::Ephemeral => matches!(kind, Some(Kind::Disk | Kind::Memory | Kind::Sqlite)),
        }
    }
}

/// Keeps `cell`, at `path`, for one read-only round of copying its directory ahead of its move: in
/// memory, its commits so far local, stopping neither its uploads nor its next commit, nor keeping
/// it from anybody; or, if it isn't in memory, held. `ESTALE` if it isn't what `of` says.
pub(crate) async fn pre_copy_hold(
    daemon: &Arc<Daemon>,
    path: &Path,
    cell: CellId,
    of: PreCopied,
) -> Result<impl Send + use<>, Errno> {
    let ephemeral = matches!(of, PreCopied::Ephemeral);
    let in_memory = daemon.table.cell(&cell_dir_key(path)).filter(|live| live.is_usable());
    let held = match &in_memory {
        Some(live) => {
            // First, as no plan is of what is left of a cell.
            live.check_gone_on()?;
            let epoch = match of {
                PreCopied::Persistent { epoch, .. } => Some(epoch),
                PreCopied::Ephemeral => None,
            };
            if live.cell() != cell
                || live.is_ephemeral() != ephemeral
                || live.writer_epoch() != epoch
                || !of.moves(live.kind())
            {
                return Err(Errno::ESTALE);
            }
            live.make_local().await?;
            None
        }
        None => {
            let held = hold_cell_alone(daemon, path).await?;
            check_whole(daemon, path).await.map_err(|err| {
                log::error!("cladefsd: {}: {err}", path.display());
                err.errno
            })?;
            let described = host_fs::blocking_async(|| {
                let says = (
                    local_cell::host_cell(path)?,
                    local_cell::host_ephemeral(path)?,
                    local_cell::host_kind(path)?,
                );
                Ok::<_, anyhow::Error>(says)
            });
            let (found, is_ephemeral, kind) = described.await.map_err(|err| {
                log::warn!("cladefsd: reading what {} is: {err:#}", path.display());
                Errno::EIO
            })?;
            if found != cell || is_ephemeral != ephemeral || !of.moves(kind) {
                return Err(Errno::ESTALE);
            }
            Some(held)
        }
    };
    if let PreCopied::Persistent { token, .. } = of
        && placement_token_on(daemon, path)? != token
    {
        return Err(Errno::ESTALE);
    }
    Ok((in_memory, held))
}
