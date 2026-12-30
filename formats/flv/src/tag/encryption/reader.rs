use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecode, WireInspect,
};

use crate::errors::FLVError;

use super::{EncryptionFilterParams, EncryptionTagHeader, SelectiveEncryptionFilterParams};

impl WireInspect for EncryptionTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let num_filters = cursor.u8(f.num_filters)?;
        let name = cursor.scope(f.amf_filter_name, amf_formats::amf0::Value::decode_wire)?;
        let filter_name = match name {
            amf_formats::amf0::Value::String(str) => str,
            _ => {
                return Err(FLVError::UnexpectedValue(format!(
                    "expect string for encryption tag header filter name, got {:?} instead",
                    name
                )));
            }
        };
        cursor.computed(f.filter_name, || {
            (
                SyntaxValue::Text(std::borrow::Cow::Owned(filter_name.clone())),
                None,
            )
        });

        let length = cursor.u24_be(f.length)?;
        Ok(EncryptionTagHeader {
            num_filters,
            filter_name,
            length,
        })
    }
}

impl WireDecode for EncryptionTagHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for EncryptionFilterParams {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let iv = cursor.array::<16>(Self::F.iv)?;
        Ok(Self { iv })
    }
}

impl WireDecode for EncryptionFilterParams {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for SelectiveEncryptionFilterParams {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let encrypted = cursor.msb_fields::<1, _, _, FLVError, _>(f.flags, |bits| {
            let encrypted = bits.bit(f.encrypted_au)?;
            bits.try_map_bits(f.reserved, 7, |value| match value {
                0 => Ok(()),
                _ => Err(FLVError::ReservedSelectiveEncryptionBits(value as u8)),
            })?;
            Ok(encrypted)
        })?;
        let iv = encrypted.then(|| cursor.array::<16>(f.iv)).transpose()?;
        Ok(Self { iv })
    }
}

impl WireDecode for SelectiveEncryptionFilterParams {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{
        BitCoding, BitHit, BitPos, BitSpan, ByteWriter, NodeStatus, ValueDomain, WireCodecError,
        WireEncode,
    };

    use super::*;

    #[test]
    fn selective_encryption_flags_and_optional_iv_partition_the_input() {
        for (raw, iv) in [
            (&b"\x00"[..], None),
            (&b"\x800123456789abcdef"[..], Some(*b"0123456789abcdef")),
        ] {
            let report = SelectiveEncryptionFilterParams::inspect_slice(raw);
            assert!(report.tree.diagnostics.is_empty());
            for params in [
                SelectiveEncryptionFilterParams::decode_exact(raw).unwrap(),
                report.parsed.unwrap(),
            ] {
                assert_eq!(params.iv, iv);
                assert_eq!(params.encode_to_vec().unwrap(), raw);
            }
            let tree = report.tree;
            let flags = tree.find_by_path("flags").unwrap();
            let encrypted = tree.find_by_path("flags.encrypted_au").unwrap();
            let reserved = tree.find_by_path("flags.reserved").unwrap();
            assert_eq!(flags.span, BitSpan::from_byte_range(0, 1));
            assert_eq!(encrypted.span.start, flags.span.start);
            assert_eq!(encrypted.span.end, BitPos::new(0, 1));
            assert_eq!(encrypted.coding, BitCoding::Flag);
            assert_eq!(encrypted.value, SyntaxValue::Bool(iv.is_some()));
            assert_eq!(encrypted.desc.semantics.domain, Some(ValueDomain::Flag));
            assert_eq!(reserved.span.start, encrypted.span.end);
            assert_eq!(reserved.span.end, flags.span.end);
            assert_eq!(reserved.coding, BitCoding::Bits(7));
            assert_eq!(reserved.value, SyntaxValue::UInt(0));
            assert_eq!(reserved.desc.semantics.domain, Some(ValueDomain::Reserved));
            for bit in 0..8 {
                let id = if bit == 0 { encrypted.id } else { reserved.id };
                assert_eq!(tree.node_at_bit(BitPos::new(0, bit)), BitHit::Node(id));
            }
            assert_eq!(
                tree.find_by_path("iv").map(|node| node.span),
                iv.map(|_| BitSpan::from_byte_range(1, 17))
            );
            assert_eq!(
                tree.root().unwrap().span,
                BitSpan::from_byte_range(0, raw.len())
            );
        }
    }

    #[test]
    fn selective_encryption_rejects_reserved_bits_before_reading_the_iv() {
        for (flag, expected) in [(0x01, 1), (0x40, 64), (0x81, 1), (0xff, 127)] {
            let raw = Bytes::from(vec![flag, 0xaa]);
            let mut plain = ByteReader::new(raw.clone());
            let (report, suffix) = SelectiveEncryptionFilterParams::inspect_prefix(raw);
            for error in [
                SelectiveEncryptionFilterParams::decode(&mut plain).unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                assert!(
                    matches!(error, FLVError::ReservedSelectiveEncryptionBits(v) if v == expected)
                );
            }
            assert_eq!(plain.into_inner(), suffix);
            assert_eq!(suffix.as_ref(), &[0xaa]);
            let reserved = report.tree.find_by_path("flags.reserved").unwrap();
            assert_eq!(reserved.status, NodeStatus::Invalid);
            assert_eq!(reserved.value, SyntaxValue::UInt(u64::from(expected)));
            assert_eq!(reserved.span.start, BitPos::new(0, 1));
            assert_eq!(reserved.span.end, BitPos::new(1, 0));
            assert_eq!(report.tree.diagnostics.len(), 1);
            assert_eq!(report.tree.diagnostics[0].node_id, reserved.id);
            assert_eq!(report.tree.diagnostics[0].span, reserved.span);
            assert!(report.tree.find_by_path("iv").is_none());
        }
    }

    #[test]
    fn selective_encryption_truncation_commits_only_complete_fields() {
        let raw = Bytes::from_static(b"\x800123456789abcdef");
        for end in 0..raw.len() {
            let mut plain = ByteReader::new(raw.slice(..end));
            let (report, suffix) =
                SelectiveEncryptionFilterParams::inspect_prefix(raw.slice(..end));
            let (path, start, size) = if end == 0 {
                ("flags", 0, 1)
            } else {
                ("iv", 1, 16)
            };
            for error in [
                SelectiveEncryptionFilterParams::decode(&mut plain).unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                let FLVError::Wire(WireCodecError::UnexpectedEof {
                    needed, remaining, ..
                }) = error
                else {
                    panic!("expected a truncated {path}");
                };
                assert_eq!((needed, remaining), (size, end - start));
            }
            assert_eq!(plain.into_inner(), suffix);
            assert_eq!(suffix, raw.slice(start..end));
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.status, NodeStatus::Truncated);
            assert_eq!(field.span.byte_range(), start..end);
            assert_eq!(report.tree.diagnostics[0].node_id, field.id);
            assert_eq!(report.tree.diagnostics[0].span, field.span);
        }
    }

    #[test]
    fn encryption_tag_header_supports_filter_names_over_512_bytes() {
        let long_name = "f".repeat(600);
        let mut buf = BytesMut::new();
        let mut bw = ByteWriter::new(&mut buf);
        bw.write_u8(1);
        amf_formats::amf0::Value::String(long_name.clone())
            .encode(&mut bw)
            .unwrap();
        bw.write_u24_be(16).unwrap();

        let report = EncryptionTagHeader::inspect_bytes(buf.freeze());
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.filter_name, long_name);
        assert_eq!(parsed.length, 16);
        assert!(report.tree.find_by_path("amf_filter_name").is_some());
        let name = report.tree.find_by_path("filter_name").unwrap();
        assert_eq!(name.value, SyntaxValue::Text(long_name.into()));
        assert!(name.value_info().is_none());
    }
}
