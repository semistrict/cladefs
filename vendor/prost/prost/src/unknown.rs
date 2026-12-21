use alloc::collections::btree_map::BTreeMap;
use alloc::vec::Vec;
use bytes::{Buf, BufMut, Bytes};

use crate::encoding::{self, DecodeContext, WireType};
use crate::error::DecodeErrorKind;
use crate::{DecodeError, Message};

/// A set of unknown fields in a protobuf message.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct UnknownFieldList {
    /// A Map of unknown unique field tags, and the data within them. This is stored as a Vec for
    /// potential repeated values
    fields: BTreeMap<u32, Vec<UnknownField>>,
}

/// An unknown field in a protobuf message.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UnknownField {
    /// An unknown field with the `Varint` wire type.
    Varint(u64),
    /// An unknown field with the `SixtyFourBit` wire type.
    SixtyFourBit(u64),
    /// An unknown field with the `LengthDelimited` wire type.
    LengthDelimited(Bytes),
    /// An unknown field with the group wire type.
    Group(UnknownFieldList),
    /// An unknown field with the `ThirtyTwoBit` wire type.
    ThirtyTwoBit(u32),
}

impl UnknownFieldList {
    /// Creates an empty [UnknownFieldList].
    pub fn new() -> Self {
        Default::default()
    }

    /// Returns `true` if no unknown fields are present.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Gets an iterator over the fields contained in this set.
    /// Each item is a tuple of the unknown field's unique field tag, and a singular unknown field
    /// stored within it
    pub fn iter(&self) -> impl Iterator<Item = (u32, &UnknownField)> {
        self.fields
            .iter()
            .flat_map(|(tag, iter)| core::iter::repeat(*tag).zip(iter))
    }
}

impl Message for UnknownFieldList {
    fn encode_raw(&self, buf: &mut impl BufMut)
    where
        Self: Sized,
    {
        for (tag, field) in self.iter() {
            match field {
                UnknownField::Varint(value) => {
                    encoding::encode_key(tag, WireType::Varint, buf);
                    encoding::encode_varint(*value, buf);
                }
                UnknownField::SixtyFourBit(value) => {
                    encoding::encode_key(tag, WireType::SixtyFourBit, buf);
                    buf.put_u64_le(*value);
                }
                UnknownField::LengthDelimited(value) => {
                    encoding::bytes::encode(tag, value, buf);
                }
                UnknownField::Group(value) => {
                    encoding::group::encode(tag, value, buf);
                }
                UnknownField::ThirtyTwoBit(value) => {
                    encoding::encode_key(tag, WireType::ThirtyTwoBit, buf);
                    buf.put_u32_le(*value);
                }
            }
        }
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError>
    where
        Self: Sized,
    {
        let field = match wire_type {
            WireType::Varint => {
                let value = encoding::decode_varint(buf)?;
                UnknownField::Varint(value)
            }
            WireType::SixtyFourBit => {
                if buf.remaining() < (u64::BITS / 8) as usize {
                    return Err(DecodeErrorKind::BufferUnderflow.into());
                }
                //https://protobuf.dev/programming-guides/encoding/
                let return_val = buf.get_u64_le();
                UnknownField::SixtyFourBit(return_val)
            }
            WireType::LengthDelimited => {
                let mut value = Bytes::default();
                encoding::bytes::merge(wire_type, &mut value, buf, ctx)?;
                UnknownField::LengthDelimited(value)
            }
            WireType::StartGroup => {
                let mut value = UnknownFieldList::default();
                encoding::group::merge(tag, wire_type, &mut value, buf, ctx)?;
                UnknownField::Group(value)
            }
            WireType::EndGroup => {
                return Err(DecodeErrorKind::UnexpectedEndGroupTag.into());
            }
            WireType::ThirtyTwoBit => {
                if buf.remaining() < (u32::BITS / 8) as usize {
                    return Err(DecodeErrorKind::BufferUnderflow.into());
                }
                //https://protobuf.dev/programming-guides/encoding/
                let return_val = buf.get_u32_le();
                UnknownField::ThirtyTwoBit(return_val)
            }
        };

        self.fields.entry(tag).or_default().push(field);
        Ok(())
    }

    fn encoded_len(&self) -> usize {
        self.iter()
            .map(|(tag, field)| match field {
                UnknownField::Varint(value) => {
                    encoding::key_len(tag) + encoding::encoded_len_varint(*value)
                }
                UnknownField::SixtyFourBit(_) => encoding::key_len(tag) + 8,
                UnknownField::LengthDelimited(value) => encoding::bytes::encoded_len(tag, value),
                UnknownField::Group(value) => encoding::group::encoded_len(tag, value),
                UnknownField::ThirtyTwoBit(_) => encoding::key_len(tag) + 4,
            })
            .sum()
    }

    fn clear(&mut self) {
        self.fields.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, PartialEq, Eq, crate::Message)]
    #[prost(prost_path = "crate")]
    struct BlankMessage {
        #[prost(unknown_fields)]
        unknown_fields: UnknownFieldList,
    }

    #[derive(Clone, PartialEq, Eq, crate::Message)]
    #[prost(prost_path = "crate")]
    struct FutureMessage {
        #[prost(uint64, tag = "1")]
        a: u64,
        #[prost(fixed32, tag = "2")]
        b: u32,
        #[prost(fixed64, tag = "3")]
        c: u64,
        #[prost(string, tag = "4")]
        d: alloc::string::String,
    }

    #[derive(Clone, PartialEq, Eq, crate::Oneof)]
    #[prost(prost_path = "crate")]
    enum KnownOneof {
        #[prost(uint64, tag = "10")]
        Known(u64),
    }

    #[derive(Clone, PartialEq, Eq, crate::Message)]
    #[prost(prost_path = "crate")]
    struct WithOneof {
        #[prost(uint64, tag = "1")]
        id: u64,
        #[prost(oneof = "KnownOneof", tags = "10")]
        kind: Option<KnownOneof>,
        #[prost(unknown_fields)]
        unknown_fields: UnknownFieldList,
    }

    #[derive(Clone, PartialEq, Eq, crate::Message)]
    #[prost(prost_path = "crate")]
    struct FutureOneofMessage {
        #[prost(uint64, tag = "1")]
        id: u64,
        #[prost(bytes, tag = "11")]
        future_variant: Vec<u8>,
    }

    #[test]
    fn roundtrips_unknown_fields_and_oneof_variants() {
        let orig = FutureMessage {
            a: 12345,
            b: 6,
            c: 7,
            d: "hello".into(),
        };
        let bytes = orig.encode_to_vec();
        let blank = BlankMessage::decode(bytes.as_slice()).unwrap();
        assert!(!blank.unknown_fields.is_empty());
        let mut iter = blank.unknown_fields.iter();
        assert_eq!(iter.next(), Some((1, &UnknownField::Varint(12345))));
        assert_eq!(iter.next(), Some((2, &UnknownField::ThirtyTwoBit(6))));
        assert_eq!(iter.next(), Some((3, &UnknownField::SixtyFourBit(7))));
        assert_eq!(
            iter.next(),
            Some((4, &UnknownField::LengthDelimited(Bytes::from_static(b"hello"))))
        );
        assert_eq!(iter.next(), None);

        let reencoded = blank.encode_to_vec();
        let decoded = FutureMessage::decode(reencoded.as_slice()).unwrap();
        assert_eq!(orig, decoded);

        let future = FutureOneofMessage {
            id: 42,
            future_variant: b"payload".to_vec(),
        };
        let old = WithOneof::decode(future.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old.id, 42);
        assert_eq!(old.kind, None);
        assert!(!old.unknown_fields.is_empty());
        let roundtripped = FutureOneofMessage::decode(old.encode_to_vec().as_slice()).unwrap();
        assert_eq!(roundtripped, future);
    }

    #[test]
    fn enforces_recursion_limit_on_nested_unknown_groups() {
        let mut buf = Vec::new();
        for _ in 0..105 {
            encoding::encode_key(99, WireType::StartGroup, &mut buf);
        }
        for _ in 0..105 {
            encoding::encode_key(99, WireType::EndGroup, &mut buf);
        }
        assert!(BlankMessage::decode(buf.as_slice()).is_err());
    }
}
