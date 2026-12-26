// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What cladefs's tests share of the data they write.

/// Bytes that don't compress, from a xorshift generator seeded by `seed`, each seed's its own:
/// framed, as a cell's closed segments are, they take as much of the host's disk as they are.
/// Eight bytes a step, as tests make and compare tens of MiB unoptimized, within the deadlines
/// they give a daemon.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed;
    let mut bytes = vec![0; len];
    for word in bytes.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        word.copy_from_slice(&state.to_le_bytes()[..word.len()]);
    }
    bytes
}
