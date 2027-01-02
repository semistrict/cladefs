// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cell directory's golden corpus (doc-28, board 10044): every frozen version of its
//! files is read by every later build. Its framed segments and extents are the extent frames'
//! family's, their footers the bucket layout's; a local checkpoint's table is the bucket layout's
//! checkpoints', so its rest alone is the cell directory's here.

use crate::layout::{FORMAT, LocalPunchTail};
use extent_device::ExtentId;
use std::collections::BTreeSet;

#[test]
fn every_frozen_version_is_read() {
    formats::golden::check::<Files>(env!("CARGO_MANIFEST_DIR"));
}

struct Files;

impl formats::golden::Family for Files {
    const FORMAT: formats::Format = FORMAT;

    fn write() -> Vec<(&'static str, Vec<u8>)> {
        let punch = LocalPunchTail {
            punched_through_commit: 12,
            punched_extents: BTreeSet::from([ExtentId::new(7, 3), ExtentId::new(7, 9)]),
        };
        vec![
            ("wal", crate::wal::golden::start()),
            ("log", crate::wal::golden::log()),
            ("local-checkpoint-rest", crate::cell::ephemeral::golden_rest()),
            ("local-checkpoint-rest-root", crate::cell::ephemeral::golden_rest_root()),
            ("ephemeral-keys", crate::upload::golden_keys()),
            (
                "local-punch",
                punch
                    .encode_for_storage(formats::gates::CURRENT_STORAGE)
                    .expect("encoding a local-punch"),
            ),
        ]
    }

    fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
        match version {
            22 => said(case, bytes),
            _ => Err(format!("no decoder of version {version}")),
        }
    }

    fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
        said(case, bytes).map(drop)
    }

    fn fingerprint(version: u32) -> Option<String> {
        assert_eq!(version, 22, "no types of version {version}");
        let types = [
            crate::wal::golden::fingerprint(),
            crate::cell::ephemeral::rest_fingerprint(),
            crate::upload::keys_fingerprint(),
            <LocalPunchTail as formats::TypeFingerprint>::fingerprint(),
        ];
        Some(types.map(|layout| layout + "\n").concat())
    }
}

/// `bytes`, the case `case`, as this build reads it, as its `{:#?}`.
fn said(case: &str, bytes: &[u8]) -> Result<String, String> {
    let said = match case {
        "wal" => crate::wal::golden::start_said(bytes),
        "log" => crate::wal::golden::log_said(bytes),
        "local-checkpoint-rest" | "local-checkpoint-rest-root" => {
            crate::cell::ephemeral::rest_said(bytes)
        }
        "ephemeral-keys" => crate::upload::keys_said(bytes),
        "local-punch" => LocalPunchTail::decode(bytes).map(|tail| format!("{tail:#?}")),
        _ => return Err(format!("no file {case}")),
    };
    said.map_err(|err| format!("{err:#}"))
}
