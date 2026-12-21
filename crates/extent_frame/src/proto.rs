// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Protobuf wire codecs (`prost::Message` with `#[prost(unknown_fields)]`) for `extent_frame`
//! segment footers and checkpoint table footers at bucket layout v45+ (`PROTO_MIN_VERSION`).

use crate::segment::{CellId, Contents, Continued, Footer, NewVersion};
use crate::table::{Appendix, Block, MAX_KEY, TableFooter};
use crate::{Corrupt, MAX_FOOTER_LEN};
use extent_device::ExtentId;
use prost::Message as _;
use std::sync::Arc;

/// First bucket layout version whose segment and table footers use Protobuf wire encoding so
/// fields added by newer builds are preserved verbatim across rewrites and copies.
pub const PROTO_MIN_VERSION: u32 = 45;

/// Verifies `unknown` contains no tag colliding with `known`.
pub(crate) fn check_unknown_tags(
    what: &str,
    unknown: &prost::UnknownFieldList,
    known: &[u32],
) -> Result<(), Corrupt> {
    for (tag, _) in unknown.iter() {
        if known.contains(&tag) {
            return Err(Corrupt(format!("{what}: unknown_fields collides with known tag {tag}")));
        }
    }
    Ok(())
}

// Fixed primitive tuple wire wrappers (`ProtoExtentId`, `ProtoRun`, `ProtoOwn`, `ProtoFrontKey`)
// capture unknown fields only to refuse them loudly as `Corrupt` on decode so the non-extensible
// contract never silently drops fields; all structured domain sub-messages (`ProtoFooter`,
// `ProtoContents`, `ProtoContinued`, `ProtoNewVersion`, `ProtoTableFooter`, `ProtoBlock`,
// `ProtoAppendix`) preserve unknown fields verbatim across rewrites and copies.

fn reject_tuple_unknown(what: &str, unknown: &prost::UnknownFieldList) -> Result<(), Corrupt> {
    if !unknown.is_empty() {
        return Err(Corrupt(format!("{what}: unexpected unknown fields on fixed tuple")));
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoExtentId {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRun {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(uint64, tag = "3")]
    offset: u64,
    #[prost(uint64, tag = "4")]
    len: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoOwn {
    #[prost(uint64, tag = "1")]
    sequence: u64,
    #[prost(uint64, tag = "2")]
    len: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoContinued {
    #[prost(uint64, tag = "1")]
    commit: u64,
    #[prost(message, repeated, tag = "2")]
    extents: Vec<ProtoRun>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoNewVersion {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint32, optional, tag = "2")]
    keep_last: Option<u32>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoContents {
    #[prost(uint64, repeated, tag = "1")]
    commits: Vec<u64>,
    #[prost(message, repeated, tag = "2")]
    extents: Vec<ProtoRun>,
    #[prost(message, repeated, tag = "3")]
    own: Vec<ProtoOwn>,
    #[prost(message, repeated, tag = "4")]
    frees: Vec<ProtoExtentId>,
    #[prost(bytes = "vec", optional, tag = "5")]
    root: Option<Vec<u8>>,
    #[prost(uint64, tag = "6")]
    next_sequence: u64,
    #[prost(uint64, optional, tag = "7")]
    capacity: Option<u64>,
    #[prost(message, optional, tag = "8")]
    continued: Option<ProtoContinued>,
    #[prost(message, repeated, tag = "9")]
    versions: Vec<ProtoNewVersion>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoFooter {
    #[prost(uint64, tag = "1")]
    cell_tenant: u64,
    #[prost(uint64, tag = "2")]
    cell_id: u64,
    #[prost(uint64, tag = "3")]
    segment: u64,
    #[prost(uint64, tag = "4")]
    epoch: u64,
    #[prost(message, optional, tag = "5")]
    contents: Option<ProtoContents>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const FOOTER_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5];
const CONTENTS_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];
const CONTINUED_KNOWN_TAGS: &[u32] = &[1, 2];
const NEW_VERSION_KNOWN_TAGS: &[u32] = &[1, 2];

fn check_contents_unknown(c: &Contents) -> Result<(), Corrupt> {
    check_unknown_tags("segment contents", &c.unknown, CONTENTS_KNOWN_TAGS)?;
    if let Some(ct) = &c.continued {
        check_unknown_tags("segment continued", &ct.unknown, CONTINUED_KNOWN_TAGS)?;
    }
    let mut seen_versions = std::collections::HashSet::with_capacity(c.versions.len());
    for v in &c.versions {
        if !seen_versions.insert(v.id) {
            return Err(Corrupt(format!("segment contents: duplicate new_version id {}", v.id)));
        }
    }
    for u in c.versions_unknown.values() {
        check_unknown_tags("segment new_version", u, NEW_VERSION_KNOWN_TAGS)?;
    }
    Ok(())
}

fn runs_to_proto(runs: &[(ExtentId, u64, u64)]) -> Vec<ProtoRun> {
    runs.iter()
        .map(|&(id, offset, len)| ProtoRun {
            cell: id.cell,
            sequence: id.sequence,
            offset,
            len,
            unknown_fields: prost::UnknownFieldList::new(),
        })
        .collect()
}

fn runs_from_proto(runs: Vec<ProtoRun>) -> Result<Vec<(ExtentId, u64, u64)>, Corrupt> {
    let mut out = Vec::with_capacity(runs.len());
    for r in runs {
        reject_tuple_unknown("segment run", &r.unknown_fields)?;
        out.push((ExtentId::new(r.cell, r.sequence), r.offset, r.len));
    }
    Ok(out)
}

/// Encodes a [`Contents`] value into raw Protobuf bytes (no version prefix).
pub(crate) fn encode_contents(c: &Contents) -> Result<Vec<u8>, Corrupt> {
    check_contents_unknown(c)?;
    let proto = contents_to_proto(c);
    let len = proto.encoded_len();
    if (len as u64) > MAX_FOOTER_LEN {
        return Err(Corrupt(format!(
            "segment contents: encoded size {len} exceeds {MAX_FOOTER_LEN}"
        )));
    }
    Ok(proto.encode_to_vec())
}

/// Decodes a [`Contents`] value from raw Protobuf bytes (no version prefix).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_contents(bytes: &[u8]) -> Result<Contents, Corrupt> {
    if (bytes.len() as u64) > MAX_FOOTER_LEN {
        return Err(Corrupt(format!(
            "segment contents: {} bytes exceeds {MAX_FOOTER_LEN}",
            bytes.len()
        )));
    }
    let proto = ProtoContents::decode(bytes)
        .map_err(|err| Corrupt(format!("segment contents: protobuf decode: {err}")))?;
    let c = contents_from_proto(proto)?;
    check_contents_unknown(&c)?;
    Ok(c)
}

fn contents_to_proto(c: &Contents) -> ProtoContents {
    ProtoContents {
        commits: c.commits.clone(),
        extents: runs_to_proto(&c.extents),
        own: c
            .own
            .iter()
            .map(|&(sequence, len)| ProtoOwn {
                sequence,
                len,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        frees: c
            .frees
            .iter()
            .map(|&id| ProtoExtentId {
                cell: id.cell,
                sequence: id.sequence,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        root: c.root.clone(),
        next_sequence: c.next_sequence,
        capacity: c.capacity,
        continued: c.continued.as_ref().map(|ct| ProtoContinued {
            commit: ct.commit,
            extents: runs_to_proto(&ct.extents),
            unknown_fields: ct.unknown.clone(),
        }),
        versions: c
            .versions
            .iter()
            .map(|v| ProtoNewVersion {
                id: v.id,
                keep_last: v.keep_last,
                unknown_fields: c.versions_unknown.get(&v.id).cloned().unwrap_or_default(),
            })
            .collect(),
        unknown_fields: c.unknown.clone(),
    }
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn contents_from_proto(c: ProtoContents) -> Result<Contents, Corrupt> {
    let extents = runs_from_proto(c.extents)?;
    let mut own = Vec::with_capacity(c.own.len());
    for o in c.own {
        reject_tuple_unknown("segment own", &o.unknown_fields)?;
        own.push((o.sequence, o.len));
    }
    let mut frees = Vec::with_capacity(c.frees.len());
    for f in c.frees {
        reject_tuple_unknown("segment free", &f.unknown_fields)?;
        frees.push(ExtentId::new(f.cell, f.sequence));
    }
    let continued = match c.continued {
        None => None,
        Some(ct) => Some(Continued {
            commit: ct.commit,
            extents: runs_from_proto(ct.extents)?,
            unknown: ct.unknown_fields,
        }),
    };
    let mut versions = Vec::with_capacity(c.versions.len());
    let mut seen_versions = std::collections::HashSet::with_capacity(c.versions.len());
    let mut versions_unknown = std::collections::BTreeMap::new();
    for v in c.versions {
        if !seen_versions.insert(v.id) {
            return Err(Corrupt(format!("segment contents: duplicate new_version id {}", v.id)));
        }
        if !v.unknown_fields.is_empty() {
            versions_unknown.insert(v.id, v.unknown_fields);
        }
        versions.push(NewVersion { id: v.id, keep_last: v.keep_last });
    }
    Ok(Contents {
        commits: c.commits,
        extents,
        own,
        frees,
        root: c.root,
        next_sequence: c.next_sequence,
        capacity: c.capacity,
        continued,
        versions,
        unknown: c.unknown_fields,
        versions_unknown,
    })
}

/// Encodes a [`Footer`] into Protobuf bytes (without the 4-byte version prefix).
pub(crate) fn encode_segment_footer(footer: &Footer) -> Result<Vec<u8>, Corrupt> {
    check_unknown_tags("segment footer", &footer.unknown, FOOTER_KNOWN_TAGS)?;
    check_contents_unknown(&footer.contents)?;
    let proto = ProtoFooter {
        cell_tenant: footer.cell.tenant,
        cell_id: footer.cell.id,
        segment: footer.segment,
        epoch: footer.epoch,
        contents: Some(contents_to_proto(&footer.contents)),
        unknown_fields: footer.unknown.clone(),
    };
    let len = proto.encoded_len();
    if (len as u64).saturating_add(4) > MAX_FOOTER_LEN {
        return Err(Corrupt(format!("a footer: encoded size {len} exceeds {MAX_FOOTER_LEN}")));
    }
    Ok(proto.encode_to_vec())
}

/// Decodes a [`Footer`] from Protobuf bytes (after the 4-byte version prefix).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_segment_footer(rest: &[u8]) -> Result<Footer, Corrupt> {
    if (rest.len() as u64).saturating_add(4) > MAX_FOOTER_LEN {
        return Err(Corrupt(format!("a footer: {} bytes exceeds {MAX_FOOTER_LEN}", rest.len())));
    }
    let proto = ProtoFooter::decode(rest)
        .map_err(|err| Corrupt(format!("a footer: protobuf decode: {err}")))?;
    let c = contents_from_proto(proto.contents.unwrap_or_default())?;
    let footer = Footer {
        cell: CellId { tenant: proto.cell_tenant, id: proto.cell_id },
        segment: proto.segment,
        epoch: proto.epoch,
        contents: c,
        unknown: proto.unknown_fields,
    };
    check_unknown_tags("segment footer", &footer.unknown, FOOTER_KNOWN_TAGS)?;
    check_contents_unknown(&footer.contents)?;
    Ok(footer)
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoFrontKey {
    #[prost(uint32, tag = "1")]
    shared: u32,
    #[prost(string, tag = "2")]
    rest: String,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBlock {
    #[prost(uint64, tag = "1")]
    first_cell: u64,
    #[prost(uint64, tag = "2")]
    first_sequence: u64,
    #[prost(uint64, tag = "3")]
    offset: u64,
    #[prost(uint32, tag = "4")]
    len: u32,
    #[prost(uint32, tag = "5")]
    crc: u32,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoAppendix {
    #[prost(uint64, tag = "1")]
    offset: u64,
    #[prost(uint64, tag = "2")]
    len: u64,
    #[prost(uint32, tag = "3")]
    crc: u32,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoTableFooter {
    #[prost(bytes = "vec", tag = "1")]
    rest: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    keys: Vec<ProtoFrontKey>,
    #[prost(message, repeated, tag = "3")]
    blocks: Vec<ProtoBlock>,
    #[prost(message, optional, tag = "4")]
    appendix: Option<ProtoAppendix>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const TABLE_FOOTER_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const BLOCK_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5];
const APPENDIX_KNOWN_TAGS: &[u32] = &[1, 2, 3];

fn shared_prefix(one: &str, other: &str) -> usize {
    let alike = one.bytes().zip(other.bytes()).take_while(|(a, b)| a == b).count();
    (0..=alike).rev().find(|&at| other.is_char_boundary(at)).unwrap_or(0)
}

/// Encodes a [`TableFooter`] into Protobuf bytes (without the 4-byte version prefix).
pub(crate) fn encode_table_footer(footer: &TableFooter) -> Result<Vec<u8>, Corrupt> {
    check_unknown_tags("table footer", &footer.unknown, TABLE_FOOTER_KNOWN_TAGS)?;
    check_unknown_tags("table appendix", &footer.appendix.unknown, APPENDIX_KNOWN_TAGS)?;
    for b in &footer.blocks {
        check_unknown_tags("table block", &b.unknown, BLOCK_KNOWN_TAGS)?;
    }
    let mut keys = Vec::with_capacity(footer.keys.len());
    let mut before = "";
    for key in &footer.keys {
        if key.len() > MAX_KEY {
            return Err(Corrupt(format!("a table's footer: a key past {MAX_KEY} bytes")));
        }
        let shared = shared_prefix(before, key);
        before = key;
        keys.push(ProtoFrontKey {
            shared: shared as u32,
            rest: key[shared..].to_owned(),
            unknown_fields: prost::UnknownFieldList::new(),
        });
    }
    let blocks = footer
        .blocks
        .iter()
        .map(|b| ProtoBlock {
            first_cell: b.first.cell,
            first_sequence: b.first.sequence,
            offset: b.offset,
            len: b.len,
            crc: b.crc,
            unknown_fields: b.unknown.clone(),
        })
        .collect();
    let proto = ProtoTableFooter {
        rest: footer.rest.clone(),
        keys,
        blocks,
        appendix: Some(ProtoAppendix {
            offset: footer.appendix.offset,
            len: footer.appendix.len,
            crc: footer.appendix.crc,
            unknown_fields: footer.appendix.unknown.clone(),
        }),
        unknown_fields: footer.unknown.clone(),
    };
    let len = proto.encoded_len();
    if (len as u64).saturating_add(4) > MAX_FOOTER_LEN {
        return Err(Corrupt(format!(
            "a table's footer: encoded size {len} exceeds {MAX_FOOTER_LEN}"
        )));
    }
    Ok(proto.encode_to_vec())
}

/// Decodes a [`TableFooter`] from Protobuf bytes (after the 4-byte version prefix), enforcing
/// front-coded key bounds (`MAX_KEY`) before allocating the expanded key strings.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_table_footer(rest: &[u8]) -> Result<TableFooter, Corrupt> {
    if (rest.len() as u64).saturating_add(4) > MAX_FOOTER_LEN {
        return Err(Corrupt(format!(
            "a table's footer: {} bytes exceeds {MAX_FOOTER_LEN}",
            rest.len()
        )));
    }
    let proto = ProtoTableFooter::decode(rest)
        .map_err(|err| Corrupt(format!("a table's footer: protobuf decode: {err}")))?;
    let mut keys: Vec<Arc<str>> = Vec::with_capacity(proto.keys.len());
    let mut buf = String::new();
    for entry in proto.keys {
        reject_tuple_unknown("table front key", &entry.unknown_fields)?;
        let before = keys.last().map_or("", |k| &**k);
        // Past what this host addresses: more than the key before has, refused below.
        let shared = usize::try_from(entry.shared).ok().and_then(|s| before.get(..s));
        let Some(shared) = shared else {
            return Err(Corrupt(
                "a table's footer: a key sharing more than the one before it".into(),
            ));
        };
        if shared.len().checked_add(entry.rest.len()).is_none_or(|len| len > MAX_KEY) {
            return Err(Corrupt(format!("a table's footer: a key past {MAX_KEY} bytes")));
        }
        buf.clear();
        buf.push_str(shared);
        buf.push_str(&entry.rest);
        keys.push(Arc::from(buf.as_str()));
    }
    let mut blocks = Vec::with_capacity(proto.blocks.len());
    for b in proto.blocks {
        check_unknown_tags("table block", &b.unknown_fields, BLOCK_KNOWN_TAGS)?;
        blocks.push(Block {
            first: ExtentId::new(b.first_cell, b.first_sequence),
            offset: b.offset,
            len: b.len,
            crc: b.crc,
            unknown: b.unknown_fields,
        });
    }
    let app = proto.appendix.unwrap_or_default();
    check_unknown_tags("table appendix", &app.unknown_fields, APPENDIX_KNOWN_TAGS)?;
    let appendix =
        Appendix { offset: app.offset, len: app.len, crc: app.crc, unknown: app.unknown_fields };
    check_unknown_tags("table footer", &proto.unknown_fields, TABLE_FOOTER_KNOWN_TAGS)?;
    Ok(TableFooter { rest: proto.rest, keys, blocks, appendix, unknown: proto.unknown_fields })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{Continued, NewVersion};
    use proptest::prelude::*;

    fn unknown_with(tag: u32, val: u64, tag2: u32, payload: &[u8]) -> prost::UnknownFieldList {
        let mut buf = Vec::new();
        prost::encoding::encode_key(tag, prost::encoding::WireType::Varint, &mut buf);
        prost::encoding::encode_varint(val, &mut buf);
        prost::encoding::bytes::encode(tag2, &payload.to_vec(), &mut buf);
        prost::UnknownFieldList::decode(buf.as_slice()).expect("decode unknown")
    }

    #[test]
    fn segment_footer_and_table_footer_preserve_unknown_and_enforce_edges() {
        let extra = unknown_with(120, u64::MAX, 121, b"future-ext");
        let extra_contents = unknown_with(130, 0, 131, b"future-contents");
        let extra_continued = unknown_with(81, 13, 82, b"cont");
        let extra_new_ver = unknown_with(83, 17, 84, b"nver");
        let extra_block = unknown_with(85, 19, 86, b"blk");
        let extra_appendix = unknown_with(87, 23, 88, b"app");
        let footer = Footer {
            cell: CellId { tenant: u64::MAX, id: 1 },
            segment: 0,
            epoch: u64::MAX,
            contents: Contents {
                commits: vec![0, 1, u64::MAX],
                extents: vec![
                    (ExtentId::new(1, 0), 0, 4096),
                    (ExtentId::new(u64::MAX, u64::MAX - 1), 4096, 0),
                ],
                frees: vec![ExtentId::new(0, 1)],
                root: Some(vec![0xaa, 0xbb]),
                next_sequence: u64::MAX,
                own: vec![(0, 0), (u64::MAX - 1, 4096)],
                continued: Some(Continued {
                    commit: u64::MAX,
                    extents: vec![(ExtentId::new(1, 2), 0, 1)],
                    unknown: extra_continued.clone(),
                }),
                capacity: Some(u64::MAX),
                versions: vec![NewVersion { id: u64::MAX, keep_last: Some(1) }],
                unknown: extra_contents.clone(),
                versions_unknown: std::collections::BTreeMap::from([(
                    u64::MAX,
                    extra_new_ver.clone(),
                )]),
            },
            unknown: extra.clone(),
        };

        let raw = footer.encode(PROTO_MIN_VERSION);
        let format = formats::Format::new("test", 31, 45);
        let decoded = Footer::decode(&raw, format).unwrap();
        assert_eq!(decoded, footer);
        assert_eq!(decoded.unknown, extra);
        assert_eq!(decoded.contents.unknown, extra_contents);
        assert_eq!(decoded.contents.continued.as_ref().unwrap().unknown, extra_continued);
        assert_eq!(decoded.contents.versions_unknown.get(&u64::MAX), Some(&extra_new_ver));

        // Pre-v45 bincode refuses non-empty unknown on Footer, Contents, Continued, or NewVersion.
        assert!(footer.try_encode(PROTO_MIN_VERSION - 1).is_err());

        // TableFooter unknown preservation (including nested Block and Appendix) + MAX_KEY edge.
        let max_key: Arc<str> = Arc::from("k".repeat(MAX_KEY));
        let tf = TableFooter {
            rest: vec![1, 2, 3],
            keys: vec![Arc::from("prefix/a"), Arc::from("prefix/b"), max_key],
            blocks: vec![Block {
                first: ExtentId::new(u64::MAX, u64::MAX - 1),
                offset: 0,
                len: 32,
                crc: u32::MAX,
                unknown: extra_block.clone(),
            }],
            appendix: Appendix { offset: 32, len: 1, crc: 0, unknown: extra_appendix.clone() },
            unknown: extra.clone(),
        };
        let tf_raw = crate::table::try_encode_footer(&tf, PROTO_MIN_VERSION).unwrap();
        let tf_dec = TableFooter::decode(&tf_raw, format).unwrap();
        assert_eq!(tf_dec, tf);
        assert_eq!(tf_dec.blocks[0].unknown, extra_block);
        assert_eq!(tf_dec.appendix.unknown, extra_appendix);
        assert!(crate::table::try_encode_footer(&tf, PROTO_MIN_VERSION - 1).is_err());

        // MAX_KEY + 1 refused on encode and decode.
        let over_key = TableFooter {
            keys: vec![Arc::from("x".repeat(MAX_KEY + 1))],
            unknown: prost::UnknownFieldList::new(),
            ..tf.clone()
        };
        assert!(crate::table::try_encode_footer(&over_key, PROTO_MIN_VERSION).is_err());

        // Invalid front-coded shared prefix > previous key length refused on decode.
        let bad_proto = ProtoTableFooter {
            rest: Vec::new(),
            keys: vec![
                ProtoFrontKey {
                    shared: 0,
                    rest: "abc".into(),
                    unknown_fields: prost::UnknownFieldList::new(),
                },
                ProtoFrontKey {
                    shared: 4,
                    rest: "d".into(),
                    unknown_fields: prost::UnknownFieldList::new(),
                },
            ],
            blocks: Vec::new(),
            appendix: None,
            unknown_fields: prost::UnknownFieldList::new(),
        };
        assert!(decode_table_footer(&bad_proto.encode_to_vec()).is_err());

        // Fixed-tuple wrappers refuse unknown fields loudly rather than dropping them.
        let bad_tuple = ProtoTableFooter {
            rest: Vec::new(),
            keys: vec![ProtoFrontKey {
                shared: 0,
                rest: "abc".into(),
                unknown_fields: unknown_with(99, 1, 100, b"nope"),
            }],
            blocks: Vec::new(),
            appendix: None,
            unknown_fields: prost::UnknownFieldList::new(),
        };
        assert!(decode_table_footer(&bad_tuple.encode_to_vec()).is_err());

        // Duplicate NewVersion id is refused on both encode and decode.
        let dup_contents = Contents {
            versions: vec![
                NewVersion { id: 7, keep_last: None },
                NewVersion { id: 7, keep_last: Some(1) },
            ],
            ..Contents::default()
        };
        assert!(dup_contents.encode_proto().is_err());
        let dup_wire = ProtoContents {
            versions: vec![
                ProtoNewVersion {
                    id: 7,
                    keep_last: None,
                    unknown_fields: unknown_with(83, 1, 84, b"a"),
                },
                ProtoNewVersion {
                    id: 7,
                    keep_last: Some(1),
                    unknown_fields: unknown_with(83, 2, 84, b"b"),
                },
            ],
            ..ProtoContents::default()
        };
        assert!(Contents::decode_proto(&dup_wire.encode_to_vec()).is_err());

        // Known tag smuggled in unknown_fields is refused on encode.
        let smuggled = unknown_with(1, 99, 200, b"x");
        let bad_tf = TableFooter { unknown: smuggled, ..tf };
        assert!(crate::table::try_encode_footer(&bad_tf, PROTO_MIN_VERSION).is_err());
    }

    proptest! {
        #[test]
        fn proptest_footer_and_table_unknown_roundtrip(
            tag1 in 50u32..5000u32,
            v1 in prop_oneof![Just(0u64), Just(1), Just(u64::MAX - 1), Just(u64::MAX), any::<u64>()],
            tag2 in 5001u32..10000u32,
            bytes in proptest::collection::vec(any::<u8>(), 0..128),
        ) {
            let extra = unknown_with(tag1, v1, tag2, &bytes);
            let contents = Contents {
                commits: vec![v1],
                next_sequence: v1,
                unknown: extra.clone(),
                ..Contents::default()
            };
            let encoded = contents.encode_proto().unwrap();
            let decoded = Contents::decode_proto(&encoded).unwrap();
            prop_assert_eq!(decoded, contents);
        }
    }
}
