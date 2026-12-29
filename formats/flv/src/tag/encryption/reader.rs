use bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecode, WireInspect};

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
        let byte = cursor.u8(f.encrypted_au)?;
        let au = ((byte >> 7) & 0b1) != 0;
        if au {
            let iv = cursor.array::<16>(f.iv)?;
            return Ok(Self { iv: Some(iv) });
        }
        Ok(SelectiveEncryptionFilterParams { iv: None })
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
    use super::*;
    use bytes::BytesMut;
    use wire_codec::{ByteWriter, WireEncode};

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
