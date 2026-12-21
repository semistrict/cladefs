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
use std::collections::BTreeMap;
use std::sync::Arc;

/// First bucket layout version whose segment and table footers use Protobuf wire encoding so
/// fields added by newer builds are preserved verbatim across rewrites and copies.
pub const PROTO_MIN_VERSION: u32 = 45;

/// Single-pointer (`Option<Box<prost::UnknownFieldList>>`) wrapper for wire leftovers on a domain
/// message. Costs 8 bytes and performs zero heap allocation in the common empty case; `None` is
/// the unique representation of an empty field list so derived `PartialEq`/`Eq` is exact.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct UnknownFields(Option<Box<prost::UnknownFieldList>>);

const _: () = assert!(std::mem::size_of::<UnknownFields>() == std::mem::size_of::<usize>());

impl UnknownFields {
    /// Empty unknown-field list (zero heap allocation).
    pub const fn new() -> Self {
        Self(None)
    }

    /// Normalizes `list`, returning `Self(None)` when empty.
    pub fn from_list(list: prost::UnknownFieldList) -> Self {
        if list.is_empty() { Self(None) } else { Self(Some(Box::new(list))) }
    }

    /// Whether no unknown fields are carried.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Borrows the underlying unknown-field list if non-empty.
    pub fn as_list(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref()
    }

    /// Clones into a `prost::UnknownFieldList` (empty when `None`).
    pub fn to_list(&self) -> prost::UnknownFieldList {
        self.0.as_deref().cloned().unwrap_or_default()
    }
}

impl From<prost::UnknownFieldList> for UnknownFields {
    fn from(list: prost::UnknownFieldList) -> Self {
        Self::from_list(list)
    }
}

impl std::fmt::Debug for UnknownFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(list) => std::fmt::Debug::fmt(list, f),
            None => std::fmt::Debug::fmt(&prost::UnknownFieldList::new(), f),
        }
    }
}

/// Boxed wire leftovers for [`Contents`] and its nested sub-messages (`Continued`, `NewVersion`).
/// Costs one pointer (`Option<Box<...>>`) when empty.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ContentsLeftovers(Option<Box<ContentsLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<ContentsLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ContentsLeftoversInner {
    pub(crate) contents: prost::UnknownFieldList,
    /// Unknown fields for the nested `Continued` sub-message, bound to `Continued::commit` so
    /// clearing or replacing `Contents::continued` never attaches stale leftovers.
    pub(crate) continued: Option<(u64, prost::UnknownFieldList)>,
    pub(crate) versions: BTreeMap<u64, prost::UnknownFieldList>,
}

impl ContentsLeftoversInner {
    fn is_empty(&self) -> bool {
        self.contents.is_empty() && self.continued.is_none() && self.versions.is_empty()
    }
}

impl ContentsLeftovers {
    /// Empty leftovers (zero heap allocation).
    pub const fn new() -> Self {
        Self(None)
    }

    /// Whether no unknown fields are carried on `Contents` or any nested sub-message.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Whether any unknown field applies to `contents` as it currently stands (ignoring orphaned
    /// `continued` / `versions` entries whose owning sub-message was cleared or replaced).
    pub(crate) fn has_for(&self, contents: &Contents) -> bool {
        let Some(i) = self.0.as_deref() else {
            return false;
        };
        if !i.contents.is_empty() {
            return true;
        }
        if let Some((commit, u)) = &i.continued
            && !u.is_empty()
            && contents.continued.as_ref().is_some_and(|ct| ct.commit == *commit)
        {
            return true;
        }
        contents.versions.iter().any(|v| i.versions.contains_key(&v.id))
    }

    pub(crate) fn from_parts(
        contents: prost::UnknownFieldList,
        continued: Option<(u64, prost::UnknownFieldList)>,
        mut versions: BTreeMap<u64, prost::UnknownFieldList>,
    ) -> Self {
        let continued = continued.filter(|(_, u)| !u.is_empty());
        versions.retain(|_, u| !u.is_empty());
        let inner = ContentsLeftoversInner { contents, continued, versions };
        if inner.is_empty() { Self(None) } else { Self(Some(Box::new(inner))) }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut ContentsLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(ContentsLeftoversInner::default()))
    }

    /// Sets unknown fields on `Contents` itself.
    pub fn with_contents(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().contents = list;
            self.normalize();
        }
        self
    }

    /// Sets unknown fields on the nested `Continued` sub-message for `commit`.
    pub fn with_continued(mut self, commit: u64, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(inner) = self.0.as_deref_mut() {
                inner.continued = None;
                self.normalize();
            }
        } else {
            self.inner_mut().continued = Some((commit, list));
        }
        self
    }

    /// Sets unknown fields on a nested `NewVersion` entry keyed by version `id`.
    pub fn with_version(mut self, id: u64, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(inner) = self.0.as_deref_mut() {
                inner.versions.remove(&id);
                self.normalize();
            }
        } else {
            self.inner_mut().versions.insert(id, list);
        }
        self
    }

    /// Unknown fields on `Contents` itself, if any.
    pub fn contents_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.contents).filter(|u| !u.is_empty())
    }

    /// Unknown fields on nested `Continued` for `commit`, if any.
    pub fn continued_fields(&self, commit: u64) -> Option<&prost::UnknownFieldList> {
        self.0
            .as_deref()
            .and_then(|i| i.continued.as_ref())
            .filter(|(c, u)| *c == commit && !u.is_empty())
            .map(|(_, u)| u)
    }

    /// Unknown fields on nested `NewVersion` of `id`, if any.
    pub fn version_fields(&self, id: u64) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().and_then(|i| i.versions.get(&id))
    }
}

impl std::fmt::Debug for ContentsLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ContentsLeftovers").field(&self.0).finish()
    }
}

/// Boxed wire leftovers for [`TableFooter`] and its nested [`Appendix`] and [`Block`] entries.
/// Costs one pointer (`Option<Box<...>>`) when empty.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TableFooterLeftovers(Option<Box<TableFooterLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<TableFooterLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TableFooterLeftoversInner {
    pub(crate) footer: prost::UnknownFieldList,
    pub(crate) appendix: prost::UnknownFieldList,
    pub(crate) blocks: BTreeMap<usize, prost::UnknownFieldList>,
}

impl TableFooterLeftoversInner {
    fn is_empty(&self) -> bool {
        self.footer.is_empty() && self.appendix.is_empty() && self.blocks.is_empty()
    }
}

impl TableFooterLeftovers {
    /// Empty leftovers (zero heap allocation).
    pub const fn new() -> Self {
        Self(None)
    }

    /// Whether no unknown fields are carried on `TableFooter`, `Appendix`, or any `Block`.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn from_parts(
        footer: prost::UnknownFieldList,
        appendix: prost::UnknownFieldList,
        mut blocks: BTreeMap<usize, prost::UnknownFieldList>,
    ) -> Self {
        blocks.retain(|_, u| !u.is_empty());
        let inner = TableFooterLeftoversInner { footer, appendix, blocks };
        if inner.is_empty() { Self(None) } else { Self(Some(Box::new(inner))) }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut TableFooterLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(TableFooterLeftoversInner::default()))
    }

    /// Sets unknown fields on `TableFooter` itself.
    pub fn with_footer(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().footer = list;
            self.normalize();
        }
        self
    }

    /// Sets unknown fields on the nested `Appendix` descriptor.
    pub fn with_appendix(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().appendix = list;
            self.normalize();
        }
        self
    }

    /// Sets unknown fields on nested `Block` at index `idx`.
    pub fn with_block(mut self, idx: usize, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(inner) = self.0.as_deref_mut() {
                inner.blocks.remove(&idx);
                self.normalize();
            }
        } else {
            self.inner_mut().blocks.insert(idx, list);
        }
        self
    }

    /// Unknown fields on `TableFooter` itself, if any.
    pub fn footer_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.footer).filter(|u| !u.is_empty())
    }

    /// Unknown fields on nested `Appendix`, if any.
    pub fn appendix_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.appendix).filter(|u| !u.is_empty())
    }

    /// Unknown fields on nested `Block` at index `idx`, if any.
    pub fn block_fields(&self, idx: usize) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().and_then(|i| i.blocks.get(&idx))
    }

    /// Keeps `footer` and `appendix` leftovers while dropping per-block leftovers (used when
    /// rewriting a table's blocks from scratch).
    pub fn without_blocks(&self) -> Self {
        match self.0.as_deref() {
            None => Self(None),
            Some(inner) => {
                Self::from_parts(inner.footer.clone(), inner.appendix.clone(), BTreeMap::new())
            }
        }
    }
}

impl std::fmt::Debug for TableFooterLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TableFooterLeftovers").field(&self.0).finish()
    }
}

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
    if let Some(u) = c.unknown.contents_fields() {
        check_unknown_tags("segment contents", u, CONTENTS_KNOWN_TAGS)?;
    }
    if let Some(ct) = &c.continued
        && let Some(u) = c.unknown.continued_fields(ct.commit)
    {
        check_unknown_tags("segment continued", u, CONTINUED_KNOWN_TAGS)?;
    }
    let mut seen_versions = std::collections::HashSet::with_capacity(c.versions.len());
    for v in &c.versions {
        if !seen_versions.insert(v.id) {
            return Err(Corrupt(format!("segment contents: duplicate new_version id {}", v.id)));
        }
        if let Some(u) = c.unknown.version_fields(v.id) {
            check_unknown_tags("segment new_version", u, NEW_VERSION_KNOWN_TAGS)?;
        }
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
    let leftovers = c.unknown.0.as_deref();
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
            unknown_fields: c.unknown.continued_fields(ct.commit).cloned().unwrap_or_default(),
        }),
        versions: c
            .versions
            .iter()
            .map(|v| ProtoNewVersion {
                id: v.id,
                keep_last: v.keep_last,
                unknown_fields: leftovers
                    .and_then(|l| l.versions.get(&v.id))
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect(),
        unknown_fields: leftovers.map(|l| l.contents.clone()).unwrap_or_default(),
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
    let mut continued_unknown = None;
    let continued = match c.continued {
        None => None,
        Some(ct) => {
            if !ct.unknown_fields.is_empty() {
                continued_unknown = Some((ct.commit, ct.unknown_fields));
            }
            Some(Continued { commit: ct.commit, extents: runs_from_proto(ct.extents)? })
        }
    };
    let mut versions = Vec::with_capacity(c.versions.len());
    let mut seen_versions = std::collections::HashSet::with_capacity(c.versions.len());
    let mut versions_unknown = BTreeMap::new();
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
        unknown: ContentsLeftovers::from_parts(
            c.unknown_fields,
            continued_unknown,
            versions_unknown,
        ),
    })
}

/// Encodes a [`Footer`] into Protobuf bytes (without the 4-byte version prefix).
pub(crate) fn encode_segment_footer(footer: &Footer) -> Result<Vec<u8>, Corrupt> {
    if let Some(u) = footer.unknown.as_list() {
        check_unknown_tags("segment footer", u, FOOTER_KNOWN_TAGS)?;
    }
    check_contents_unknown(&footer.contents)?;
    let proto = ProtoFooter {
        cell_tenant: footer.cell.tenant,
        cell_id: footer.cell.id,
        segment: footer.segment,
        epoch: footer.epoch,
        contents: Some(contents_to_proto(&footer.contents)),
        unknown_fields: footer.unknown.to_list(),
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
    check_unknown_tags("segment footer", &proto.unknown_fields, FOOTER_KNOWN_TAGS)?;
    let footer = Footer {
        cell: CellId { tenant: proto.cell_tenant, id: proto.cell_id },
        segment: proto.segment,
        epoch: proto.epoch,
        contents: c,
        unknown: UnknownFields::from_list(proto.unknown_fields),
    };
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
    let leftovers = footer.unknown.0.as_deref();
    if let Some(inner) = leftovers {
        check_unknown_tags("table footer", &inner.footer, TABLE_FOOTER_KNOWN_TAGS)?;
        check_unknown_tags("table appendix", &inner.appendix, APPENDIX_KNOWN_TAGS)?;
        for u in inner.blocks.values() {
            check_unknown_tags("table block", u, BLOCK_KNOWN_TAGS)?;
        }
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
        .enumerate()
        .map(|(idx, b)| ProtoBlock {
            first_cell: b.first.cell,
            first_sequence: b.first.sequence,
            offset: b.offset,
            len: b.len,
            crc: b.crc,
            unknown_fields: leftovers.and_then(|l| l.blocks.get(&idx)).cloned().unwrap_or_default(),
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
            unknown_fields: leftovers.map(|l| l.appendix.clone()).unwrap_or_default(),
        }),
        unknown_fields: leftovers.map(|l| l.footer.clone()).unwrap_or_default(),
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
    let mut blocks_unknown = BTreeMap::new();
    for (idx, b) in proto.blocks.into_iter().enumerate() {
        check_unknown_tags("table block", &b.unknown_fields, BLOCK_KNOWN_TAGS)?;
        if !b.unknown_fields.is_empty() {
            blocks_unknown.insert(idx, b.unknown_fields);
        }
        blocks.push(Block {
            first: ExtentId::new(b.first_cell, b.first_sequence),
            offset: b.offset,
            len: b.len,
            crc: b.crc,
        });
    }
    let app = proto.appendix.unwrap_or_default();
    check_unknown_tags("table appendix", &app.unknown_fields, APPENDIX_KNOWN_TAGS)?;
    let appendix = Appendix { offset: app.offset, len: app.len, crc: app.crc };
    check_unknown_tags("table footer", &proto.unknown_fields, TABLE_FOOTER_KNOWN_TAGS)?;
    let unknown =
        TableFooterLeftovers::from_parts(proto.unknown_fields, app.unknown_fields, blocks_unknown);
    Ok(TableFooter { rest: proto.rest, keys, blocks, appendix, unknown })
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
                }),
                capacity: Some(u64::MAX),
                versions: vec![NewVersion { id: u64::MAX, keep_last: Some(1) }],
                unknown: ContentsLeftovers::new()
                    .with_contents(extra_contents.clone())
                    .with_continued(u64::MAX, extra_continued.clone())
                    .with_version(u64::MAX, extra_new_ver.clone()),
            },
            unknown: UnknownFields::from_list(extra.clone()),
        };

        let raw = footer.encode(PROTO_MIN_VERSION);
        let format = formats::Format::new("test", 31, 45);
        let decoded = Footer::decode(&raw, format).unwrap();
        assert_eq!(decoded, footer);
        assert_eq!(decoded.unknown.as_list(), Some(&extra));
        assert_eq!(decoded.contents.unknown.contents_fields(), Some(&extra_contents));
        assert_eq!(decoded.contents.unknown.continued_fields(u64::MAX), Some(&extra_continued));
        assert_eq!(decoded.contents.unknown.version_fields(u64::MAX), Some(&extra_new_ver));

        // Replacing or clearing `continued` drops the old commit's leftovers and does not block
        // pre-v45 encoding when no other leftovers remain.
        let mut replaced_ct = Contents {
            continued: Some(Continued { commit: 1, extents: Vec::new() }),
            unknown: ContentsLeftovers::new().with_continued(1, extra_continued.clone()),
            ..Contents::default()
        };
        assert!(replaced_ct.has_unknown());
        replaced_ct.continued = Some(Continued { commit: 2, extents: Vec::new() });
        assert!(!replaced_ct.has_unknown());
        let rt_ct = Contents::decode_proto(&replaced_ct.encode_proto().unwrap()).unwrap();
        assert!(rt_ct.unknown.is_empty());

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
            }],
            appendix: Appendix { offset: 32, len: 1, crc: 0 },
            unknown: TableFooterLeftovers::new()
                .with_footer(extra.clone())
                .with_appendix(extra_appendix.clone())
                .with_block(0, extra_block.clone()),
        };
        let tf_raw = crate::table::try_encode_footer(&tf, PROTO_MIN_VERSION).unwrap();
        let tf_dec = TableFooter::decode(&tf_raw, format).unwrap();
        assert_eq!(tf_dec, tf);
        assert_eq!(tf_dec.unknown.block_fields(0), Some(&extra_block));
        assert_eq!(tf_dec.unknown.appendix_fields(), Some(&extra_appendix));
        assert!(crate::table::try_encode_footer(&tf, PROTO_MIN_VERSION - 1).is_err());

        // MAX_KEY + 1 refused on encode and decode.
        let over_key = TableFooter {
            keys: vec![Arc::from("x".repeat(MAX_KEY + 1))],
            unknown: TableFooterLeftovers::new(),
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
        let bad_tf =
            TableFooter { unknown: TableFooterLeftovers::new().with_footer(smuggled), ..tf };
        assert!(crate::table::try_encode_footer(&bad_tf, PROTO_MIN_VERSION).is_err());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn footer_type_sizes_stay_bounded() {
        // Bounds against main (8a31c2be9, 64-bit) sizes:
        // Continued: 32 B (+0), Contents: 200 B (+8 -> 208), Footer: 232 B (+16 -> 248),
        // Block: 32 B (+0), Appendix: 24 B (+0), TableFooter: 96 B (+8 -> 104).
        assert!(
            std::mem::size_of::<Continued>() <= 32,
            "Continued grew to {}",
            std::mem::size_of::<Continued>()
        );
        assert!(
            std::mem::size_of::<Contents>() <= 208,
            "Contents grew to {}",
            std::mem::size_of::<Contents>()
        );
        assert!(
            std::mem::size_of::<Footer>() <= 248,
            "Footer grew to {}",
            std::mem::size_of::<Footer>()
        );
        assert!(
            std::mem::size_of::<Block>() <= 32,
            "Block grew to {}",
            std::mem::size_of::<Block>()
        );
        assert!(
            std::mem::size_of::<Appendix>() <= 24,
            "Appendix grew to {}",
            std::mem::size_of::<Appendix>()
        );
        assert!(
            std::mem::size_of::<TableFooter>() <= 104,
            "TableFooter grew to {}",
            std::mem::size_of::<TableFooter>()
        );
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
                unknown: ContentsLeftovers::new().with_contents(extra),
                ..Contents::default()
            };
            let encoded = contents.encode_proto().unwrap();
            let decoded = Contents::decode_proto(&encoded).unwrap();
            prop_assert_eq!(decoded, contents);
        }
    }
}
