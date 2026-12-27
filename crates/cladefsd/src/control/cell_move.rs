// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A move of an ephemeral cell to another host as a VM manager makes one: the calls of a hand-over,
//! in their order, each on the host it is for. A VM's cells move by one each, all at the same time.
//! cladefs's tests and drivers move cells by it; the daemon has no part in it.

use super::proto::cladefsd_client::CladefsdClient;
use super::proto::*;
use cladefs_core::CellId;
use prost::Message;
use tonic::transport::Channel;
use tonic::{Response, Status};

/// The plan of a move, the peer address of the host the cell is on, and the digest of what that host
/// holds of it once [`CellMove::start`] had it reserve the cell.
#[derive(Clone, Debug, PartialEq)]
pub struct CellMove(ReceiveCellHandoverRequest);

impl CellMove {
    /// A move of `cell`, an ephemeral one, from the host of the incarnation `source`, serving its
    /// peers at `peer`, to the one of `target` ([`incarnation`]).
    pub fn new(cell: CellId, (source, peer): (u64, &str), target: u64) -> Self {
        let mut secret = Vec::with_capacity(32);
        while secret.len() < 32 {
            let word: u64 = node_local::sim_random_u64().unwrap_or_else(rand::random);
            secret.extend_from_slice(&word.to_le_bytes());
        }
        let moved = HandoverCell {
            cell: cell.id,
            source_incarnation: source,
            target_incarnation: target,
            ..Default::default()
        };
        let plan = CellHandover { secret, tenant: cell.tenant, cells: vec![moved] };
        Self(ReceiveCellHandoverRequest {
            plan: Some(plan),
            peer: peer.to_owned(),
            digests: Vec::new(),
        })
    }

    /// Has the source, `source`, let the target copy the cell while it is open.
    pub async fn allow(
        &self,
        source: &mut CladefsdClient<Channel>,
    ) -> Result<Response<AllowCellPreCopyResponse>, Status> {
        source.allow_cell_pre_copy(AllowCellPreCopyRequest { plan: self.0.plan.clone() }).await
    }

    /// Has the target, `target`, copy the cell while it is open, in `rounds` rounds at most,
    /// ended by one that sent no more than a MiB.
    pub async fn pre_copy(
        &self,
        target: &mut CladefsdClient<Channel>,
        rounds: u32,
    ) -> Result<Response<PreCopyCellHandoverResponse>, Status> {
        let request = PreCopyCellHandoverRequest {
            plan: self.0.plan.clone(),
            peer: self.0.peer.clone(),
            max_rounds: rounds,
            stop_below_bytes: 1 << 20,
        };
        target.pre_copy_cell_handover(request).await
    }

    /// Has the source reserve the cell for the target, closed: `EBUSY` while it is open. It opens on
    /// neither host from here until [`CellMove::receive`] or [`CellMove::abort`].
    pub async fn start(
        &mut self,
        source: &mut CladefsdClient<Channel>,
    ) -> Result<Response<()>, Status> {
        let request = StartCellHandoverRequest { plan: self.0.plan.clone() };
        let started = source.start_cell_handover(request).await?.into_inner();
        self.0.digests = started.digests;
        Ok(Response::new(()))
    }

    /// Has the target take the cell that [`CellMove::start`] had reserved for it.
    pub async fn receive(
        &self,
        target: &mut CladefsdClient<Channel>,
    ) -> Result<Response<ReceiveCellHandoverResponse>, Status> {
        target.receive_cell_handover(self.0.clone()).await
    }

    /// Has the source remove the copy it left, the target having the cell since [`CellMove::receive`].
    pub async fn finish(
        &self,
        source: &mut CladefsdClient<Channel>,
    ) -> Result<Response<FinishCellHandoverResponse>, Status> {
        source.finish_cell_handover(FinishCellHandoverRequest { plan: self.0.plan.clone() }).await
    }

    /// Has the source take the cell back, the move cancelled: `EEXIST` if the target has it.
    pub async fn abort(
        &self,
        source: &mut CladefsdClient<Channel>,
    ) -> Result<Response<AbortCellHandoverResponse>, Status> {
        source.abort_cell_handover(AbortCellHandoverRequest { plan: self.0.plan.clone() }).await
    }

    /// The move in hexadecimal, for a driver's command line.
    pub fn to_hex(&self) -> String {
        self.0.encode_to_vec().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The move that [`CellMove::to_hex`] made `hex` of.
    pub fn from_hex(hex: &str) -> Option<Self> {
        let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
        // Not hexadecimal: no move.
        let byte = |pair: &[u8; 2]| u8::from_str_radix(str::from_utf8(pair).ok()?, 16).ok();
        let bytes: Vec<u8> = pairs.iter().map(byte).collect::<Option<_>>()?;
        // Not one either.
        let decoded = ReceiveCellHandoverRequest::decode(bytes.as_slice()).ok()?;
        rest.is_empty().then_some(Self(decoded))
    }
}

/// The incarnation of the host of `client`'s daemon, by which a plan names it.
pub async fn incarnation(client: &mut CladefsdClient<Channel>) -> Result<Response<u64>, Status> {
    let stats =
        client.get_stats(GetStatsRequest { leave_out_vms: true, ..Default::default() }).await?;
    Ok(Response::new(stats.into_inner().incarnation))
}
