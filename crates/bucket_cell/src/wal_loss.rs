// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Permanent, operator-authorized loss of a durable volume. One create-only object per
//! UUID in the root bucket.

use crate::{
    Error,
    bucket::{self, Bucket, ByteRange, PutMode},
    layout,
};
use serde::{Deserialize, Serialize};

const FORMAT: formats::Format = formats::Format::new("wal loss", 2, 2);
const MAX_REASON: usize = 512;
const MAX_BYTES: usize = 64 << 10;

fn path(id: [u8; 16]) -> String {
    format!("{}{}", layout::LOST_WAL_VOLUMES, layout::format_wal_uuid(id))
}

/// A volume-loss declaration stored at `lost-wal-volumes/<uuid>` in the root bucket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Declaration {
    format: u32,
    volume: String,
    at: u64,
    reason: String,
    /// Fields of a newer build's, kept.
    #[serde(flatten)]
    unknown: serde_json::Map<String, serde_json::Value>,
}

fn encode(id: [u8; 16], at: u64, reason: &str) -> Result<Vec<u8>, Error> {
    if !layout::is_valid_wal_uuid(id)
        || reason.len() > MAX_REASON
        || reason.chars().any(char::is_control)
    {
        return Err(Error::Corrupt(
            "expected a WAL UUIDv7 and at most 512 bytes of printable reason".into(),
        ));
    }
    let decl = Declaration {
        format: FORMAT.current,
        volume: layout::format_wal_uuid(id),
        at,
        reason: reason.to_owned(),
        unknown: serde_json::Map::new(),
    };
    let mut bytes = serde_json::to_vec_pretty(&decl)
        .map_err(|e| Error::Corrupt(format!("encoding WAL loss declaration: {e}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode(id: [u8; 16], bytes: &[u8]) -> Result<Declaration, Error> {
    let invalid = || {
        Error::Corrupt(format!("invalid WAL loss declaration for {}", layout::format_wal_uuid(id)))
    };
    if !layout::is_valid_wal_uuid(id) || bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    let decl: Declaration = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    FORMAT.check(decl.format).map_err(|e| Error::Corrupt(e.to_string()))?;
    if decl.volume != layout::format_wal_uuid(id)
        || decl.reason.len() > MAX_REASON
        || decl.reason.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(decl)
}

/// The first declaration wins, including its timestamp and reason.
pub async fn declare(root: &impl Bucket, id: [u8; 16], reason: &str) -> Result<(), Error> {
    crate::gates::check_writable_or_reread(root).await?;
    let bytes = bytes::Bytes::from(encode(id, root.now(), reason)?);
    let name = path(id);
    let mut failures = 0;
    loop {
        match root.put(&name, bytes.clone(), PutMode::Create).await {
            Ok(_) => {
                crate::trace_peer_wal!(
                    None,
                    crate::spec_trace::PeerWalEventKind::DeclarePeerLoss { backup_inc: id }
                );
                return Ok(());
            }
            Err(bucket::Error::AlreadyExists) => {
                // A lost reply can mean our own declaration is already present.
                if declared(root, id).await? {
                    return Ok(());
                }
                return Err(Error::Lost(name));
            }
            Err(err) => bucket::failed(root, &mut failures, err, &name).await?,
        }
    }
}

pub(crate) async fn declared(root: &impl Bucket, id: [u8; 16]) -> Result<bool, Error> {
    // One byte beyond MAX_BYTES distinguishes oversized objects without buffering the rest.
    let name = path(id);
    let range = ByteRange::Bounded(0..(MAX_BYTES + 1) as u64);
    let bytes = match root.get_range(&name, range).await {
        Ok(bytes) => bytes,
        Err(bucket::Error::NotFound) => return Ok(false),
        Err(bucket::Error::Refused(reason)) => {
            return Err(bucket::Refused::of(&name, reason).into());
        }
        Err(err) => return Err(Error::Read(format!("{name}: {err}"))),
    };
    decode(id, &bytes)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: [u8; 16] = [1, 2, 3, 4, 5, 6, 0x70, 8, 0x80, 10, 11, 12, 13, 14, 15, 16];

    struct Loss;

    impl formats::golden::Family for Loss {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            vec![("lost", encode(ID, 123, "volume destroyed").unwrap())]
        }

        fn written(version: u32, _: &str, bytes: &[u8]) -> Result<String, String> {
            if version != 2 {
                return Err(format!("no decoder of version {version}"));
            }
            decode(ID, bytes).map(|loss| format!("{loss:#?}")).map_err(|err| err.to_string())
        }

        fn read(_: &str, bytes: &[u8]) -> Result<(), String> {
            decode(ID, bytes).map(drop).map_err(|err| err.to_string())
        }
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<Loss>(env!("CARGO_MANIFEST_DIR"));
    }

    #[test]
    fn a_newer_builds_fields_are_read_past_and_kept() {
        let volume = layout::format_wal_uuid(ID);
        let newer = format!(
            r#"{{"format":2,"volume":"{volume}","at":123,"reason":"destroyed","operator":"ops"}}"#
        );
        let loss = decode(ID, newer.as_bytes()).unwrap();
        assert_eq!((loss.at, loss.reason.as_str()), (123, "destroyed"));
        assert_eq!(loss.unknown["operator"], "ops");
    }

    #[test]
    fn only_an_intact_declaration_for_this_volume_authorizes_loss() {
        let mut other = ID;
        other[15] ^= 1;
        for n in [0, 1, MAX_REASON - 1, MAX_REASON, MAX_REASON + 1] {
            let bytes = encode(ID, u64::MAX, &"x".repeat(n));
            if n > MAX_REASON {
                assert!(bytes.is_err());
                continue;
            }
            let bytes = bytes.unwrap();
            let decl = decode(ID, &bytes).unwrap();
            assert_eq!(decl.at, u64::MAX);
            assert_eq!(decl.reason.len(), n);
            assert!(decode(other, &bytes).is_err());
        }
        let uuid = layout::format_wal_uuid(ID);
        for bad in [
            String::new(),
            "not json".to_owned(),
            "[]".to_owned(),
            format!(r#"{{"format":0,"volume":"{uuid}","at":1,"reason":""}}"#),
            format!(r#"{{"format":{},"volume":"{uuid}","at":1,"reason":""}}"#, FORMAT.oldest - 1),
            format!(r#"{{"format":{},"volume":"{uuid}","at":1,"reason":""}}"#, FORMAT.current + 1),
            format!(r#"{{"format":2,"volume":"{uuid}","at":1,"reason":"bad\nline"}}"#),
            format!(
                r#"{{"format":2,"volume":"{uuid}","at":1,"reason":"{}"}}"#,
                "x".repeat(MAX_REASON + 1)
            ),
            format!(r#"{{"format":2,"volume":"not-a-uuid","at":1,"reason":""}}"#),
        ] {
            assert!(decode(ID, bad.as_bytes()).is_err(), "should refuse {bad:?}");
        }
        let oversized = vec![b' '; MAX_BYTES + 1];
        assert!(decode(ID, &oversized).is_err());
        formats::adversarial::assert_decoder_survives(
            "wal loss",
            &encode(ID, 123, "volume destroyed").unwrap(),
            |bytes| decode(ID, bytes),
        );
    }
}
