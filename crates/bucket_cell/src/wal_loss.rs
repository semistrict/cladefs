// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Permanent, operator-authorized loss of a Peer WAL backup daemon boot. One create-only object
//! per boot ID (v3, `lost-wal-volumes/<Padded(boot_id)>`, storage 15) or legacy UUIDv7 (v2,
//! `lost-wal-volumes/<uuid>`, storage 14) in the root bucket.

use crate::{
    Error,
    bucket::{self, Bucket, ByteRange, PutMode},
    layout::{self, WalId},
};
use serde::{Deserialize, Serialize};

/// Frozen format family of WAL loss declarations (doc-28):
/// - v2 (storage 14): `lost-wal-volumes/<uuid-v7>`, `volume` is the canonical hyphenated UUIDv7.
/// - v3 (storage 15): `lost-wal-volumes/<Padded(boot_id)>`, `volume` is `base32_id::Short(boot_id)`.
pub const FORMAT: formats::Format = formats::Format::new("wal loss", 2, 3);
const MAX_REASON: usize = 512;
const MAX_BYTES: usize = 64 << 10;

/// The version of [`FORMAT`] written to a bucket at `storage` (doc-28), if this build writes that.
pub fn format_for_storage(storage: u32) -> Result<u32, formats::GateError> {
    use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE, check_writable_storage};
    const _: () = assert!(
        OLDEST_WRITABLE_STORAGE == 14
            && CURRENT_STORAGE == 15
            && FORMAT.oldest == 2
            && FORMAT.current == 3,
        "the storage versions written changed, or wal loss format did: update format_for_storage"
    );
    check_writable_storage(storage)?;
    Ok(match storage {
        14 => 2,
        15 => 3,
        _ => unreachable!("checked writable storage range"),
    })
}

fn path_v2(uuid: [u8; 16]) -> String {
    format!("{}{}", layout::LOST_WAL_VOLUMES, layout::format_wal_uuid(uuid))
}

fn path_v3(boot_id: u64) -> String {
    format!("{}{}", layout::LOST_WAL_VOLUMES, base32_id::Padded(boot_id))
}

/// Returns the bucket key used when writing a loss declaration for `id` at `storage`.
pub fn key_for_storage(id: WalId, storage: u32) -> Result<String, Error> {
    let format = format_for_storage(storage)?;
    id.check().map_err(Error::Corrupt)?;
    Ok(match (format, id) {
        (3, WalId::Boot(boot_id)) => path_v3(boot_id),
        _ => path_v2(id.to_wire_uuid()),
    })
}

/// A WAL loss declaration stored under `lost-wal-volumes/` in the root bucket.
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

fn encode_for_storage(
    id: WalId,
    storage: u32,
    at: u64,
    reason: &str,
) -> Result<(String, Vec<u8>), Error> {
    let format = format_for_storage(storage)?;
    if id.check().is_err() || reason.len() > MAX_REASON || reason.chars().any(char::is_control) {
        return Err(Error::Corrupt(
            "expected a valid boot ID or legacy WAL UUIDv7 and at most 512 bytes of printable \
             reason"
                .into(),
        ));
    }
    let (key, written_format, volume) = match (format, id) {
        (3, WalId::Boot(boot_id)) => (path_v3(boot_id), 3, base32_id::Short(boot_id).to_string()),
        _ => {
            let uuid = id.to_wire_uuid();
            (path_v2(uuid), 2, layout::format_wal_uuid(uuid))
        }
    };
    let decl = Declaration {
        format: written_format,
        volume,
        at,
        reason: reason.to_owned(),
        unknown: serde_json::Map::new(),
    };
    let mut bytes = serde_json::to_vec_pretty(&decl)
        .map_err(|e| Error::Corrupt(format!("encoding WAL loss declaration: {e}")))?;
    bytes.push(b'\n');
    Ok((key, bytes))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode(expected_format: Option<u32>, id: WalId, bytes: &[u8]) -> Result<Declaration, Error> {
    let invalid = || Error::Corrupt(format!("invalid WAL loss declaration for {id}"));
    if id.check().is_err() || bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    let decl: Declaration = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    FORMAT.check(decl.format).map_err(|e| Error::Corrupt(e.to_string()))?;
    if expected_format.is_some_and(|want| decl.format != want) {
        return Err(invalid());
    }
    let expected_volume = match decl.format {
        2 => layout::format_wal_uuid(id.to_wire_uuid()),
        3 => {
            let WalId::Boot(boot_id) = id else {
                return Err(invalid());
            };
            base32_id::Short(boot_id).to_string()
        }
        _ => return Err(invalid()),
    };
    if decl.volume != expected_volume
        || decl.reason.len() > MAX_REASON
        || decl.reason.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(decl)
}

/// The first declaration wins, including its timestamp and reason.
pub async fn declare(root: &impl Bucket, id: WalId, reason: &str) -> Result<(), Error> {
    crate::gates::check_writable_or_reread(root).await?;
    let storage = root.ratchet().storage();
    let (name, raw) = encode_for_storage(id, storage, root.now(), reason)?;
    let bytes = bytes::Bytes::from(raw);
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

async fn read_one(
    root: &impl Bucket,
    name: &str,
    expected_format: u32,
    id: WalId,
) -> Result<bool, Error> {
    // One byte beyond MAX_BYTES distinguishes oversized objects without buffering the rest.
    let range = ByteRange::Bounded(0..(MAX_BYTES + 1) as u64);
    let bytes = match root.get_range(name, range).await {
        Ok(bytes) => bytes,
        Err(bucket::Error::NotFound) => return Ok(false),
        Err(bucket::Error::Refused(reason)) => {
            return Err(bucket::Refused::of(name, reason).into());
        }
        Err(err) => return Err(Error::Read(format!("{name}: {err}"))),
    };
    decode(Some(expected_format), id, &bytes)?;
    Ok(true)
}

pub(crate) async fn declared(root: &impl Bucket, id: WalId) -> Result<bool, Error> {
    id.check().map_err(Error::Corrupt)?;
    match id {
        WalId::Boot(boot_id) => {
            if read_one(root, &path_v3(boot_id), 3, id).await? {
                return Ok(true);
            }
            // Fall back to v2 key written before ratcheting to storage 15.
            read_one(root, &path_v2(id.to_wire_uuid()), 2, id).await
        }
        WalId::LegacyUuid(uuid) => read_one(root, &path_v2(uuid), 2, id).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LEGACY_ID: [u8; 16] = [1, 2, 3, 4, 5, 6, 0x70, 8, 0x80, 10, 11, 12, 13, 14, 15, 16];
    const BOOT_ID: u64 = 0xfedc_ba98_7654_3211;

    struct Loss;

    impl formats::golden::Family for Loss {
        const FORMAT: formats::Format = FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            let (_, bytes) =
                encode_for_storage(WalId::Boot(BOOT_ID), 15, 123, "volume destroyed").unwrap();
            vec![("lost", bytes)]
        }

        fn written(version: u32, _: &str, bytes: &[u8]) -> Result<String, String> {
            let id = match version {
                2 => WalId::LegacyUuid(LEGACY_ID),
                3 => WalId::Boot(BOOT_ID),
                _ => return Err(format!("no decoder of version {version}")),
            };
            decode(Some(version), id, bytes)
                .map(|loss| format!("{loss:#?}"))
                .map_err(|err| err.to_string())
        }

        fn read(_: &str, bytes: &[u8]) -> Result<(), String> {
            // Version 2 corpus uses LEGACY_ID; version 3 corpus uses BOOT_ID.
            let decl: Declaration = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
            let id = match decl.format {
                2 => WalId::LegacyUuid(LEGACY_ID),
                3 => WalId::Boot(BOOT_ID),
                other => return Err(format!("unexpected format {other}")),
            };
            decode(Some(decl.format), id, bytes).map(drop).map_err(|err| err.to_string())
        }
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<Loss>(env!("CARGO_MANIFEST_DIR"));
    }

    #[test]
    fn a_newer_builds_fields_are_read_past_and_kept() {
        let volume = layout::format_wal_uuid(LEGACY_ID);
        let newer = format!(
            r#"{{"format":2,"volume":"{volume}","at":123,"reason":"destroyed","operator":"ops"}}"#
        );
        let loss = decode(Some(2), WalId::LegacyUuid(LEGACY_ID), newer.as_bytes()).unwrap();
        assert_eq!((loss.at, loss.reason.as_str()), (123, "destroyed"));
        assert_eq!(loss.unknown["operator"], "ops");

        let boot_vol = base32_id::Short(BOOT_ID);
        let newer_v3 = format!(
            r#"{{"format":3,"volume":"{boot_vol}","at":456,"reason":"pod gone","operator":"ops"}}"#
        );
        let loss_v3 = decode(Some(3), WalId::Boot(BOOT_ID), newer_v3.as_bytes()).unwrap();
        assert_eq!((loss_v3.at, loss_v3.reason.as_str()), (456, "pod gone"));
        assert_eq!(loss_v3.unknown["operator"], "ops");
    }

    #[test]
    fn storage_ratchet_gates_v2_and_v3_and_rejects_illegal_combinations() {
        // Storage 14 writes v2 with deterministic wire UUID; storage 15 writes v3 with base32 boot ID.
        let (key14, bytes14) =
            encode_for_storage(WalId::Boot(BOOT_ID), 14, 100, "pre-ratchet").unwrap();
        assert_eq!(key14, path_v2(WalId::Boot(BOOT_ID).to_wire_uuid()));
        let d14 = decode(Some(2), WalId::Boot(BOOT_ID), &bytes14).unwrap();
        assert_eq!(d14.format, 2);
        assert!(decode(Some(3), WalId::Boot(BOOT_ID), &bytes14).is_err());

        let (key15, bytes15) =
            encode_for_storage(WalId::Boot(BOOT_ID), 15, 200, "post-ratchet").unwrap();
        assert_eq!(key15, path_v3(BOOT_ID));
        let d15 = decode(Some(3), WalId::Boot(BOOT_ID), &bytes15).unwrap();
        assert_eq!(d15.format, 3);
        assert!(decode(Some(2), WalId::Boot(BOOT_ID), &bytes15).is_err());

        // Legacy UUID always writes v2 even on storage 15, and is refused by v3 decoder.
        let (key_legacy, bytes_legacy) =
            encode_for_storage(WalId::LegacyUuid(LEGACY_ID), 15, 300, "legacy").unwrap();
        assert_eq!(key_legacy, path_v2(LEGACY_ID));
        assert_eq!(decode(Some(2), WalId::LegacyUuid(LEGACY_ID), &bytes_legacy).unwrap().format, 2);
        assert!(decode(Some(3), WalId::LegacyUuid(LEGACY_ID), &bytes_legacy).is_err());

        // Zero boot_id and out-of-floor storage versions are refused.
        assert!(encode_for_storage(WalId::Boot(0), 15, 1, "").is_err());
        assert!(encode_for_storage(WalId::Boot(BOOT_ID), 13, 1, "").is_err());
        assert!(encode_for_storage(WalId::Boot(BOOT_ID), 16, 1, "").is_err());

        // Illegal combination: format 3 carrying a UUID, or format 2 carrying a base32 short ID.
        let uuid = layout::format_wal_uuid(WalId::Boot(BOOT_ID).to_wire_uuid());
        let short = base32_id::Short(BOOT_ID);
        let v3_with_uuid = format!(r#"{{"format":3,"volume":"{uuid}","at":1,"reason":""}}"#);
        let v2_with_short = format!(r#"{{"format":2,"volume":"{short}","at":1,"reason":""}}"#);
        assert!(decode(None, WalId::Boot(BOOT_ID), v3_with_uuid.as_bytes()).is_err());
        assert!(decode(None, WalId::Boot(BOOT_ID), v2_with_short.as_bytes()).is_err());
    }

    #[test]
    fn only_an_intact_declaration_for_this_volume_authorizes_loss() {
        let mut other = LEGACY_ID;
        other[15] ^= 1;
        for n in [0, 1, MAX_REASON - 1, MAX_REASON, MAX_REASON + 1] {
            let encoded =
                encode_for_storage(WalId::LegacyUuid(LEGACY_ID), 14, u64::MAX, &"x".repeat(n));
            if n > MAX_REASON {
                assert!(encoded.is_err());
                continue;
            }
            let (_, bytes) = encoded.unwrap();
            let decl = decode(Some(2), WalId::LegacyUuid(LEGACY_ID), &bytes).unwrap();
            assert_eq!(decl.at, u64::MAX);
            assert_eq!(decl.reason.len(), n);
            assert!(decode(Some(2), WalId::LegacyUuid(other), &bytes).is_err());
        }
        let uuid = layout::format_wal_uuid(LEGACY_ID);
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
            assert!(
                decode(None, WalId::LegacyUuid(LEGACY_ID), bad.as_bytes()).is_err(),
                "should refuse {bad:?}"
            );
        }
        let oversized = vec![b' '; MAX_BYTES + 1];
        assert!(decode(None, WalId::LegacyUuid(LEGACY_ID), &oversized).is_err());
        let (_, v3_sample) =
            encode_for_storage(WalId::Boot(BOOT_ID), 15, 123, "volume destroyed").unwrap();
        formats::adversarial::assert_decoder_survives("wal loss", &v3_sample, |bytes| {
            decode(None, WalId::Boot(BOOT_ID), bytes)
        });
    }
}
