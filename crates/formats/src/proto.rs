// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Checked, zero-dependency Protobuf binary wire-format reader and writer with unknown-field
//! preservation (board 17515).
//!
//! Used by extensible frozen format families (`bucket events`, `bucket layout` v42+,
//! `cell directory` v22+) so that a newer build can add fields without bumping a family's version,
//! and every older build that decodes and re-encodes or copies an object keeps the raw wire bytes
//! of every field it does not recognize verbatim.
//!
//! Wire encoding follows standard Protobuf 3 binary encoding (varints, packed repeated integers,
//! length-delimited strings/bytes/submessages), so payloads are 100% wire-compatible with `prost`
//! and any other Protobuf implementation.

/// Maximum valid Protobuf field number (`2^29 - 1`).
pub const MAX_FIELD_NUMBER: u32 = (1 << 29) - 1;

/// Maximum nesting depth allowed when skipping deprecated Protobuf groups (`StartGroup`/`EndGroup`).
pub const MAX_GROUP_DEPTH: usize = 32;

/// Protobuf wire types (3-bit tag suffix).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WireType {
    Varint = 0,
    Fixed64 = 1,
    Bytes = 2,
    StartGroup = 3,
    EndGroup = 4,
    Fixed32 = 5,
}

impl WireType {
    fn from_u8(raw: u8) -> Result<Self, ProtoError> {
        match raw {
            0 => Ok(Self::Varint),
            1 => Ok(Self::Fixed64),
            2 => Ok(Self::Bytes),
            3 => Ok(Self::StartGroup),
            4 => Ok(Self::EndGroup),
            5 => Ok(Self::Fixed32),
            other => Err(ProtoError::InvalidWireType(other)),
        }
    }
}

/// Errors decoding or validating untrusted Protobuf wire bytes.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    #[error("protobuf: truncated {0}")]
    Truncated(&'static str),
    #[error("protobuf: invalid varint")]
    InvalidVarint,
    #[error("protobuf: invalid field number {0}")]
    InvalidFieldNumber(u32),
    #[error("protobuf: invalid wire type {0}")]
    InvalidWireType(u8),
    #[error("protobuf: unexpected end-group tag {0}")]
    UnexpectedEndGroup(u32),
    #[error("protobuf: group nesting exceeds limit of {MAX_GROUP_DEPTH}")]
    GroupDepthExceeded,
    #[error("protobuf: tag {tag} wire type mismatch (expected {expected:?}, found {found:?})")]
    WireTypeMismatch { tag: u32, expected: WireType, found: WireType },
    #[error("protobuf: tag {tag} exceeds element limit {limit}")]
    TooManyElements { tag: u32, limit: usize },
    #[error("protobuf: tag {tag} is not valid UTF-8")]
    InvalidUtf8 { tag: u32 },
    #[error("protobuf: tag {tag} overflows {kind}")]
    Overflow { tag: u32, kind: &'static str },
    #[error("protobuf: unknown fields contain known tag {tag}")]
    KnownTagInUnknown { tag: u32 },
    #[error("protobuf: {len} bytes exceeds limit of {limit}")]
    TooLarge { len: usize, limit: usize },
    #[error("protobuf: tag {tag}: {reason}")]
    InvalidValue { tag: u32, reason: String },
}

/// Raw Protobuf wire bytes of fields unrecognized by this build, kept verbatim across rewrites
/// and copies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct UnknownFields(Vec<u8>);

impl UnknownFields {
    /// Empty unknown-field buffer.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// True if no unknown fields were preserved.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Encoded byte length of the preserved unknown fields.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Raw Protobuf wire bytes of the preserved unknown fields.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Consumes `self` and returns the raw wire bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// Appends one already-validated raw wire field slice (produced by [`Reader::next_field`]).
    pub fn push_raw_field(&mut self, raw: &[u8]) {
        self.0.extend_from_slice(raw);
    }

    /// Appends all unknown fields from `other`.
    pub fn extend_from(&mut self, other: &Self) {
        self.0.extend_from_slice(&other.0);
    }

    /// Parses and validates raw Protobuf wire bytes as unknown fields, refusing malformed wire
    /// syntax or any field whose tag is in `known_tags`.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn from_raw(bytes: &[u8], known_tags: &[u32]) -> Result<Self, ProtoError> {
        let mut reader = Reader::new(bytes);
        while let Some(field) = reader.next_field()? {
            if known_tags.contains(&field.tag) {
                return Err(ProtoError::KnownTagInUnknown { tag: field.tag });
            }
        }
        Ok(Self(bytes.to_vec()))
    }

    /// Validates that `self` holds well-formed Protobuf wire fields and none of `known_tags`.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn validate(&self, known_tags: &[u32]) -> Result<(), ProtoError> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut reader = Reader::new(&self.0);
        while let Some(field) = reader.next_field()? {
            if known_tags.contains(&field.tag) {
                return Err(ProtoError::KnownTagInUnknown { tag: field.tag });
            }
        }
        Ok(())
    }
}

/// Decoded wire value of one Protobuf field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
    Group(&'a [u8]),
}

impl Value<'_> {
    pub const fn wire_type(&self) -> WireType {
        match self {
            Self::Varint(_) => WireType::Varint,
            Self::Fixed64(_) => WireType::Fixed64,
            Self::Bytes(_) => WireType::Bytes,
            Self::Fixed32(_) => WireType::Fixed32,
            Self::Group(_) => WireType::StartGroup,
        }
    }
}

/// One decoded Protobuf wire field together with its exact raw slice in the input buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    pub tag: u32,
    pub value: Value<'a>,
    pub raw: &'a [u8],
}

impl<'a> Field<'a> {
    /// Extracts a `u64` from a varint field.
    pub fn u64(&self) -> Result<u64, ProtoError> {
        match self.value {
            Value::Varint(v) => Ok(v),
            other => Err(ProtoError::WireTypeMismatch {
                tag: self.tag,
                expected: WireType::Varint,
                found: other.wire_type(),
            }),
        }
    }

    /// Extracts a `u32` from a varint field, refusing values past `u32::MAX`.
    pub fn u32(&self) -> Result<u32, ProtoError> {
        let v = self.u64()?;
        u32::try_from(v).map_err(|_| ProtoError::Overflow { tag: self.tag, kind: "u32" })
    }

    /// Extracts a `u16` from a varint field, refusing values past `u16::MAX`.
    pub fn u16(&self) -> Result<u16, ProtoError> {
        let v = self.u64()?;
        u16::try_from(v).map_err(|_| ProtoError::Overflow { tag: self.tag, kind: "u16" })
    }

    /// Extracts a `u8` from a varint field, refusing values past `u8::MAX`.
    pub fn u8(&self) -> Result<u8, ProtoError> {
        let v = self.u64()?;
        u8::try_from(v).map_err(|_| ProtoError::Overflow { tag: self.tag, kind: "u8" })
    }

    /// Extracts a `bool` from a varint field (`0` or `1`; refuses other values at the trust
    /// boundary).
    pub fn bool(&self) -> Result<bool, ProtoError> {
        match self.u64()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(ProtoError::InvalidValue {
                tag: self.tag,
                reason: format!("invalid bool varint {other}"),
            }),
        }
    }

    /// Extracts a length-delimited byte slice.
    pub fn bytes(&self) -> Result<&'a [u8], ProtoError> {
        match self.value {
            Value::Bytes(b) => Ok(b),
            other => Err(ProtoError::WireTypeMismatch {
                tag: self.tag,
                expected: WireType::Bytes,
                found: other.wire_type(),
            }),
        }
    }

    /// Extracts a UTF-8 string from a length-delimited field.
    pub fn str(&self) -> Result<&'a str, ProtoError> {
        std::str::from_utf8(self.bytes()?).map_err(|_| ProtoError::InvalidUtf8 { tag: self.tag })
    }

    /// Extracts an exact-size byte array from a length-delimited field.
    pub fn fixed_bytes<const N: usize>(&self) -> Result<[u8; N], ProtoError> {
        let bytes = self.bytes()?;
        bytes.try_into().map_err(|_| ProtoError::InvalidValue {
            tag: self.tag,
            reason: format!("expected {N} bytes, got {}", bytes.len()),
        })
    }

    /// Appends one (unpacked varint) or many (packed length-delimited varints) `u64` values to
    /// `out`, matching Protobuf 3's packed/unpacked compatibility rule.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn packed_u64s(&self, out: &mut Vec<u64>) -> Result<(), ProtoError> {
        self.packed_u64s_bounded(out, usize::MAX)
    }

    /// Like [`Self::packed_u64s`], refusing before pushing once `out.len() >= limit` so untrusted
    /// packed varints cannot amplify allocations beyond a decoder's memory budget.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn packed_u64s_bounded(&self, out: &mut Vec<u64>, limit: usize) -> Result<(), ProtoError> {
        match self.value {
            Value::Varint(v) => {
                if out.len() >= limit {
                    return Err(ProtoError::TooManyElements { tag: self.tag, limit });
                }
                out.push(v);
                Ok(())
            }
            Value::Bytes(slice) => {
                let mut sub = Reader::new(slice);
                while !sub.is_empty() {
                    if out.len() >= limit {
                        return Err(ProtoError::TooManyElements { tag: self.tag, limit });
                    }
                    out.push(sub.read_varint()?);
                }
                Ok(())
            }
            other => Err(ProtoError::WireTypeMismatch {
                tag: self.tag,
                expected: WireType::Bytes,
                found: other.wire_type(),
            }),
        }
    }

    /// Appends one (unpacked varint) or many (packed length-delimited varints) `u32` values to
    /// `out`.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn packed_u32s(&self, out: &mut Vec<u32>) -> Result<(), ProtoError> {
        match self.value {
            Value::Varint(v) => {
                let v = u32::try_from(v)
                    .map_err(|_| ProtoError::Overflow { tag: self.tag, kind: "u32" })?;
                out.push(v);
                Ok(())
            }
            Value::Bytes(slice) => {
                let mut sub = Reader::new(slice);
                while !sub.is_empty() {
                    let v = sub.read_varint()?;
                    let v = u32::try_from(v)
                        .map_err(|_| ProtoError::Overflow { tag: self.tag, kind: "u32" })?;
                    out.push(v);
                }
                Ok(())
            }
            other => Err(ProtoError::WireTypeMismatch {
                tag: self.tag,
                expected: WireType::Bytes,
                found: other.wire_type(),
            }),
        }
    }
}

/// Checked cursor over untrusted Protobuf wire bytes.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Starts reading `bytes` from offset 0.
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// True if all bytes have been consumed.
    pub const fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    /// Reads the next Protobuf wire field, or `Ok(None)` at EOF.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn next_field(&mut self) -> Result<Option<Field<'a>>, ProtoError> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        let start = self.pos;
        let (tag, wire) = self.read_key()?;
        let value = match wire {
            WireType::Varint => Value::Varint(self.read_varint()?),
            WireType::Fixed64 => {
                let slice = self.take(8, "fixed64")?;
                let arr: [u8; 8] = slice.try_into().map_err(|_| ProtoError::Truncated("fixed64"))?;
                Value::Fixed64(u64::from_le_bytes(arr))
            }
            WireType::Bytes => {
                let len_u64 = self.read_varint()?;
                let len = usize::try_from(len_u64)
                    .map_err(|_| ProtoError::Overflow { tag, kind: "length" })?;
                let slice = self.take(len, "length-delimited field")?;
                Value::Bytes(slice)
            }
            WireType::Fixed32 => {
                let slice = self.take(4, "fixed32")?;
                let arr: [u8; 4] = slice.try_into().map_err(|_| ProtoError::Truncated("fixed32"))?;
                Value::Fixed32(u32::from_le_bytes(arr))
            }
            WireType::StartGroup => {
                let group_start = self.pos;
                let group_end = self.skip_group(tag, 1)?;
                let body = self
                    .bytes
                    .get(group_start..group_end)
                    .ok_or(ProtoError::Truncated("group"))?;
                Value::Group(body)
            }
            WireType::EndGroup => return Err(ProtoError::UnexpectedEndGroup(tag)),
        };
        let raw = self.bytes.get(start..self.pos).ok_or(ProtoError::Truncated("field"))?;
        Ok(Some(Field { tag, value, raw }))
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn skip_group(&mut self, expected_tag: u32, depth: usize) -> Result<usize, ProtoError> {
        if depth > MAX_GROUP_DEPTH {
            return Err(ProtoError::GroupDepthExceeded);
        }
        loop {
            if self.pos >= self.bytes.len() {
                return Err(ProtoError::Truncated("group"));
            }
            let before_end = self.pos;
            let (tag, wire) = self.read_key()?;
            match wire {
                WireType::Varint => {
                    self.read_varint()?;
                }
                WireType::Fixed64 => {
                    self.take(8, "fixed64")?;
                }
                WireType::Bytes => {
                    let len_u64 = self.read_varint()?;
                    let len = usize::try_from(len_u64)
                        .map_err(|_| ProtoError::Overflow { tag, kind: "length" })?;
                    self.take(len, "length-delimited field")?;
                }
                WireType::Fixed32 => {
                    self.take(4, "fixed32")?;
                }
                WireType::StartGroup => {
                    let next_depth =
                        depth.checked_add(1).ok_or(ProtoError::GroupDepthExceeded)?;
                    self.skip_group(tag, next_depth)?;
                }
                WireType::EndGroup => {
                    if tag != expected_tag {
                        return Err(ProtoError::UnexpectedEndGroup(tag));
                    }
                    return Ok(before_end);
                }
            }
        }
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn read_key(&mut self) -> Result<(u32, WireType), ProtoError> {
        let key = self.read_varint()?;
        let key_u32 = u32::try_from(key).map_err(|_| ProtoError::InvalidFieldNumber(0))?;
        let wire = WireType::from_u8((key_u32 & 0x07) as u8)?;
        let tag = key_u32 >> 3;
        if tag == 0 || tag > MAX_FIELD_NUMBER {
            return Err(ProtoError::InvalidFieldNumber(tag));
        }
        Ok((tag, wire))
    }

    /// Reads one unsigned base-128 varint (at most 10 bytes, fitting in `u64`).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn read_varint(&mut self) -> Result<u64, ProtoError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for step in 0..10u32 {
            let byte = *self.bytes.get(self.pos).ok_or(ProtoError::Truncated("varint"))?;
            self.pos = self.pos.checked_add(1).ok_or(ProtoError::Truncated("varint"))?;
            if step == 9 && byte > 1 {
                return Err(ProtoError::InvalidVarint);
            }
            let payload = u64::from(byte & 0x7f);
            let shifted = payload.checked_shl(shift).ok_or(ProtoError::InvalidVarint)?;
            value |= shifted;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift = shift.checked_add(7).ok_or(ProtoError::InvalidVarint)?;
        }
        Err(ProtoError::InvalidVarint)
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], ProtoError> {
        let end = self.pos.checked_add(len).ok_or(ProtoError::Truncated(what))?;
        let slice = self.bytes.get(self.pos..end).ok_or(ProtoError::Truncated(what))?;
        self.pos = end;
        Ok(slice)
    }
}

/// Protobuf binary wire-format encoder.
#[derive(Clone, Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Creates an empty encoder.
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Creates an encoder pre-allocated for `cap` bytes.
    pub fn with_capacity(cap: usize) -> Self {
        Self { buf: Vec::with_capacity(cap) }
    }

    /// Current encoded length in bytes.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True if nothing has been written yet.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Borrowed encoded bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes `self` and returns the encoded bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Writes an unsigned base-128 varint.
    pub fn write_varint(&mut self, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    /// Writes a field key `(tag << 3) | wire_type`.
    pub fn write_tag(&mut self, tag: u32, wire: WireType) {
        debug_assert!(tag >= 1 && tag <= MAX_FIELD_NUMBER);
        let key = (u64::from(tag) << 3) | u64::from(wire as u8);
        self.write_varint(key);
    }

    /// Writes a proto3 `uint64` scalar (omitted when 0).
    pub fn write_uint64(&mut self, tag: u32, value: u64) {
        if value != 0 {
            self.write_uint64_always(tag, value);
        }
    }

    /// Writes a `uint64` field unconditionally (even when 0).
    pub fn write_uint64_always(&mut self, tag: u32, value: u64) {
        self.write_tag(tag, WireType::Varint);
        self.write_varint(value);
    }

    /// Writes an optional `uint64` field (emitted whenever `Some`, even if 0).
    pub fn write_opt_uint64(&mut self, tag: u32, value: Option<u64>) {
        if let Some(v) = value {
            self.write_uint64_always(tag, v);
        }
    }

    /// Writes a proto3 `uint32` scalar (omitted when 0).
    pub fn write_uint32(&mut self, tag: u32, value: u32) {
        if value != 0 {
            self.write_uint32_always(tag, value);
        }
    }

    /// Writes a `uint32` field unconditionally (even when 0).
    pub fn write_uint32_always(&mut self, tag: u32, value: u32) {
        self.write_tag(tag, WireType::Varint);
        self.write_varint(u64::from(value));
    }

    /// Writes an optional `uint32` field (emitted whenever `Some`, even if 0).
    pub fn write_opt_uint32(&mut self, tag: u32, value: Option<u32>) {
        if let Some(v) = value {
            self.write_uint32_always(tag, v);
        }
    }

    /// Writes a proto3 `bool` scalar (omitted when false).
    pub fn write_bool(&mut self, tag: u32, value: bool) {
        if value {
            self.write_bool_always(tag, true);
        }
    }

    /// Writes a `bool` field unconditionally.
    pub fn write_bool_always(&mut self, tag: u32, value: bool) {
        self.write_tag(tag, WireType::Varint);
        self.write_varint(u64::from(value));
    }

    /// Writes a fixed 64-bit value (wire type 1).
    pub fn write_fixed64(&mut self, tag: u32, value: u64) {
        self.write_tag(tag, WireType::Fixed64);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a fixed 32-bit value (wire type 5).
    pub fn write_fixed32(&mut self, tag: u32, value: u32) {
        self.write_tag(tag, WireType::Fixed32);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a proto3 `bytes` field (omitted when empty).
    pub fn write_bytes(&mut self, tag: u32, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.write_bytes_always(tag, bytes);
        }
    }

    /// Writes a `bytes` field unconditionally (even when empty).
    pub fn write_bytes_always(&mut self, tag: u32, bytes: &[u8]) {
        self.write_tag(tag, WireType::Bytes);
        self.write_varint(bytes.len() as u64);
        self.buf.extend_from_slice(bytes);
    }

    /// Writes an optional `bytes` field (emitted whenever `Some`, even if empty).
    pub fn write_opt_bytes(&mut self, tag: u32, bytes: Option<&[u8]>) {
        if let Some(b) = bytes {
            self.write_bytes_always(tag, b);
        }
    }

    /// Writes a proto3 `string` field (omitted when empty).
    pub fn write_string(&mut self, tag: u32, s: &str) {
        if !s.is_empty() {
            self.write_bytes_always(tag, s.as_bytes());
        }
    }

    /// Writes a `string` field unconditionally (even when empty).
    pub fn write_string_always(&mut self, tag: u32, s: &str) {
        self.write_bytes_always(tag, s.as_bytes());
    }

    /// Writes an optional `string` field (emitted whenever `Some`, even if empty).
    pub fn write_opt_string(&mut self, tag: u32, s: Option<&str>) {
        if let Some(s) = s {
            self.write_string_always(tag, s);
        }
    }

    /// Writes a packed repeated `uint64` field (omitted when empty, matching proto3/`prost`).
    pub fn write_packed_uint64(&mut self, tag: u32, values: &[u64]) {
        if values.is_empty() {
            return;
        }
        let mut sub = Writer::with_capacity(values.len() * 2);
        for &v in values {
            sub.write_varint(v);
        }
        self.write_bytes_always(tag, sub.as_bytes());
    }

    /// Writes a packed repeated `uint32` field (omitted when empty).
    pub fn write_packed_uint32(&mut self, tag: u32, values: &[u32]) {
        if values.is_empty() {
            return;
        }
        let mut sub = Writer::with_capacity(values.len() * 2);
        for &v in values {
            sub.write_varint(u64::from(v));
        }
        self.write_bytes_always(tag, sub.as_bytes());
    }

    /// Writes a nested submessage unconditionally (even if its body is 0 bytes, matching proto3
    /// message-field presence).
    pub fn write_message(&mut self, tag: u32, encode: impl FnOnce(&mut Writer)) {
        let mut sub = Writer::new();
        encode(&mut sub);
        self.write_bytes_always(tag, sub.as_bytes());
    }

    /// Appends raw unknown-field bytes verbatim.
    pub fn write_unknown(&mut self, unknown: &UnknownFields) {
        self.buf.extend_from_slice(unknown.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_wire_types_and_unknown_preservation() {
        let mut w = Writer::new();
        w.write_uint64(1, 0); // omitted
        w.write_uint64(2, 42);
        w.write_opt_uint64(3, Some(0));
        w.write_string(4, "hello");
        w.write_packed_uint64(5, &[1, 300, u64::MAX]);
        w.write_fixed64(90, 0x0123_4567_89ab_cdef);
        w.write_fixed32(91, 0xdead_beef);
        w.write_bytes_always(92, b"future-payload");
        w.write_uint64_always(93, 999);
        let bytes = w.into_bytes();

        let known = [1, 2, 3, 4, 5];
        let mut reader = Reader::new(&bytes);
        let mut unknown = UnknownFields::new();
        let mut got_2 = 0u64;
        let mut got_3 = None;
        let mut got_4 = String::new();
        let mut got_5 = Vec::new();
        while let Some(field) = reader.next_field().unwrap() {
            match field.tag {
                2 => got_2 = field.u64().unwrap(),
                3 => got_3 = Some(field.u64().unwrap()),
                4 => got_4 = field.str().unwrap().to_owned(),
                5 => field.packed_u64s(&mut got_5).unwrap(),
                _ => unknown.push_raw_field(field.raw),
            }
        }
        assert_eq!(got_2, 42);
        assert_eq!(got_3, Some(0));
        assert_eq!(got_4, "hello");
        assert_eq!(got_5, vec![1, 300, u64::MAX]);
        assert!(!unknown.is_empty());
        unknown.validate(&known).unwrap();

        // Re-encode with mutated known field; unknown bytes survive verbatim.
        let mut w2 = Writer::new();
        w2.write_uint64(2, 100);
        w2.write_opt_uint64(3, got_3);
        w2.write_string(4, &got_4);
        w2.write_packed_uint64(5, &got_5);
        w2.write_unknown(&unknown);
        let bytes2 = w2.into_bytes();

        let mut reader2 = Reader::new(&bytes2);
        let mut unknown2 = UnknownFields::new();
        while let Some(field) = reader2.next_field().unwrap() {
            if !known.contains(&field.tag) {
                unknown2.push_raw_field(field.raw);
            }
        }
        assert_eq!(unknown2, unknown);
    }

    #[test]
    fn groups_and_malformed_wire_bytes_are_handled_safely() {
        // Valid group (tag 77, StartGroup .. varint tag 1 = 5 .. EndGroup 77).
        let mut group = Writer::new();
        group.write_tag(77, WireType::StartGroup);
        group.write_uint64(1, 5);
        group.write_tag(77, WireType::EndGroup);
        let group_bytes = group.into_bytes();
        let u = UnknownFields::from_raw(&group_bytes, &[1]).unwrap();
        assert_eq!(u.as_bytes(), group_bytes.as_slice());

        // Reject field 0 (e.g. trailing 0x00).
        assert!(matches!(
            UnknownFields::from_raw(&[0x00], &[]),
            Err(ProtoError::InvalidFieldNumber(0))
        ));
        // Reject invalid wire types 6 and 7.
        assert!(matches!(
            UnknownFields::from_raw(&[(1 << 3) | 6], &[]),
            Err(ProtoError::InvalidWireType(6))
        ));
        assert!(matches!(
            UnknownFields::from_raw(&[(1 << 3) | 7], &[]),
            Err(ProtoError::InvalidWireType(7))
        ));
        // Reject standalone EndGroup.
        assert!(matches!(
            UnknownFields::from_raw(&[(1 << 3) | 4], &[]),
            Err(ProtoError::UnexpectedEndGroup(1))
        ));
        // Reject mismatched EndGroup.
        let mut bad_group = Writer::new();
        bad_group.write_tag(77, WireType::StartGroup);
        bad_group.write_tag(78, WireType::EndGroup);
        assert!(matches!(
            UnknownFields::from_raw(bad_group.as_bytes(), &[]),
            Err(ProtoError::UnexpectedEndGroup(78))
        ));
        // Reject excessive group nesting.
        let mut deep = Writer::new();
        for _ in 0..=MAX_GROUP_DEPTH {
            deep.write_tag(5, WireType::StartGroup);
        }
        assert!(matches!(
            UnknownFields::from_raw(deep.as_bytes(), &[]),
            Err(ProtoError::GroupDepthExceeded)
        ));
        // Reject varint overflow (10th byte > 1) and >10-byte varint.
        let overflow_varint = [0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        assert!(matches!(
            UnknownFields::from_raw(&overflow_varint, &[]),
            Err(ProtoError::InvalidVarint)
        ));
        // Reject known tag inside UnknownFields.
        let mut known_tag = Writer::new();
        known_tag.write_uint64(3, 1);
        assert!(matches!(
            UnknownFields::from_raw(known_tag.as_bytes(), &[3]),
            Err(ProtoError::KnownTagInUnknown { tag: 3 })
        ));
        // Reject truncated length-delimited field.
        assert!(matches!(
            UnknownFields::from_raw(&[(1 << 3) | 2, 10, 1, 2], &[]),
            Err(ProtoError::Truncated(_))
        ));
    }
}
