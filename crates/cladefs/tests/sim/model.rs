// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Use the daemon's backup identifier as the model's opaque incarnation.

pub use cladefs_model::model::*;

pub type CellModel = cladefs_model::CellModel<bucket_cell::layout::WalId>;
pub type ClusterModel = cladefs_model::ClusterModel<bucket_cell::layout::WalId>;

/// Whether `refused` says that Peer WAL `incarnation` holds the cell
/// (`bucket_cell::Error::WalHeld`), which it does by naming it. A cell that something else has for
/// now is refused with the same code, and its head may name a dead backup all the same (board
/// 20041): that passes by itself, and a hold only by the backup's return or its declared loss.
pub fn says_wal_held(refused: &tonic::Status, incarnation: bucket_cell::layout::WalId) -> bool {
    refused.code() == tonic::Code::FailedPrecondition
        && refused.message().contains(&incarnation.to_string())
}
