use amf_formats::{
    amf0::{Amf0DecodeContext, Value},
    errors::AmfResult,
};
use bytes::Buf;
use either::Either;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
};

use crate::{
    errors::FLVError,
    tag::{
        audio_tag_header::AudioTagHeader,
        encryption::{
            EncryptionFilterParams, EncryptionTagHeader, FilterParams,
            SelectiveEncryptionFilterParams,
        },
        flv_tag_header::{FLVTagHeader, FLVTagType},
        video_tag_header::VideoTagHeader,
    },
};

use super::{FLVTagBody, FLVTagBodyWithFilter, Filter};

fn decode_script_data<C: ByteCursor>(cursor: &mut C) -> AmfResult<Vec<Value>> {
    let f = &FLVTagBodyWithFilter::F;
    let mut ctx = Amf0DecodeContext::default();
    let mut values = Vec::new();
    while cursor.has_remaining() {
        let value = cursor.scope_indexed(f.value, values.len() as u32, |c| {
            Value::decode_wire_with(c, &mut ctx)
        });
        // Script metadata is optional. Both playback and inspection retain
        // the complete AMF prefix and consume the rest of the bounded tag.
        match value {
            Ok(value) => values.push(value),
            Err(_) => {
                if cursor.has_remaining() {
                    cursor.remaining_bytes(f.unparsed);
                }
                break;
            }
        }
    }
    Ok(values)
}

impl WireInspect for Filter {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let tag_header = cursor.scope(f.encryption_header, EncryptionTagHeader::decode_wire)?;
        let filter_params = cursor.sub_bytes(
            f.filter_params,
            tag_header.length as usize,
            |sub| match tag_header.filter_name.as_str() {
                EncryptionTagHeader::ENCRYPTION => {
                    Ok(Either::Left(EncryptionFilterParams::decode_wire(sub)?))
                }
                EncryptionTagHeader::SELECTIVE_ENCRYPTION => Ok(Either::Right(
                    SelectiveEncryptionFilterParams::decode_wire(sub)?,
                )),
                name => Err(FLVError::UnexpectedValue(format!(
                    "expect Encryption or SE for filter name, got {} instead",
                    name
                ))),
            },
        )?;

        Ok(Filter {
            encryption_header: tag_header,
            filter_params: FilterParams { filter_params },
        })
    }
}

impl WireDecode for Filter {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspectWith<&FLVTagHeader> for FLVTagBodyWithFilter {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: &FLVTagHeader,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        cursor.sub_bytes(f.body, header.data_size as usize, |sub| {
            let filter = if !header.filter_enabled {
                None
            } else {
                Some(sub.scope(f.filter, Filter::decode_wire)?)
            };

            match header.tag_type {
                FLVTagType::Audio => {
                    let tag_header = AudioTagHeader::decode_wire(sub)?;
                    let body = sub.remaining_bytes(f.payload);

                    Ok(FLVTagBodyWithFilter {
                        filter,
                        body: FLVTagBody::Audio {
                            header: tag_header,
                            body,
                        },
                    })
                }
                FLVTagType::Video => {
                    let tag_header = VideoTagHeader::decode_wire(sub)?;
                    let body = sub.remaining_bytes(f.payload);

                    Ok(FLVTagBodyWithFilter {
                        filter,
                        body: FLVTagBody::Video {
                            header: tag_header,
                            body,
                        },
                    })
                }
                FLVTagType::Script => {
                    let value = sub.scope(f.script_data, decode_script_data)?;
                    Ok(FLVTagBodyWithFilter {
                        filter,
                        body: FLVTagBody::Script { value },
                    })
                }
            }
        })
    }
}

impl WireDecodeWith<&FLVTagHeader> for FLVTagBodyWithFilter {
    type Error = FLVError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: &FLVTagHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    use super::*;
    use crate::tag::FLVTag;

    fn script_tag(body: &[u8]) -> Bytes {
        let mut bytes = vec![0; FLVTagHeader::LEN];
        bytes[0] = FLVTagType::Script.into();
        bytes[1..4].copy_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(body);
        bytes.into()
    }

    #[test]
    fn script_values_and_nested_properties_keep_tag_offsets() {
        let mut body = b"\x02\0\x0aonMetaData\x08\0\0\0\x02\0\x08duration\0".to_vec();
        body.extend_from_slice(&42.5f64.to_be_bytes());
        body.extend_from_slice(b"\0\x09keyframes\x03\0\x05times\x0a\0\0\0\x02\0");
        let time_start = FLVTagHeader::LEN + body.len();
        body.extend_from_slice(&1.25f64.to_be_bytes());
        // Boolean, nested and outer object ends, then a top-level reference
        // to the ECMA array. The reference table spans the entire script.
        body.extend_from_slice(b"\x01\x01\0\0\x09\0\0\x09\x07\0\0");
        let tag = script_tag(&body);
        let report = FLVTag::inspect_bytes(tag.clone());
        let tree = &report.tree;
        assert!(report.is_ok(), "{tree}");
        let script = tree.find_by_path("script_data").unwrap();
        assert_eq!(script.span.byte_range(), FLVTagHeader::LEN..tag.len());
        let event = tree.find_by_path("script_data.value[0].string").unwrap();
        assert_eq!(event.value, SyntaxValue::Text("onMetaData".into()));
        assert_eq!(event.span.byte_range(), 14..24);
        let property = tree.find_by_path("value[1].property[0]").unwrap();
        assert_eq!(property.meaning.as_deref(), Some("duration"));
        assert_eq!(property.span.byte_range(), 29..48);
        let key = tree.find_by_path("value[1].property[0].key").unwrap();
        assert_eq!(key.value, SyntaxValue::Text("duration".into()));
        assert_eq!(&tag[key.span.byte_range()], b"duration");
        let duration = tree.find_by_path("value[1].property[0].number").unwrap();
        assert_eq!(duration.span.byte_range(), 40..48);
        assert_eq!(duration.value, SyntaxValue::Float(42.5));
        let time = tree
            .find_by_path("value[1].property[1].property[0].entry[0].number")
            .unwrap();
        assert_eq!(time.value, SyntaxValue::Float(1.25));
        assert_eq!(time.span.byte_range(), time_start..time_start + 8);
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(time_start + 7)),
            BitHit::Node(time.id)
        );
        let flag = tree.find_by_path("entry[1].boolean").unwrap();
        assert_eq!(flag.value, SyntaxValue::Bool(true));
        assert_eq!(
            tree.find_by_path("value[1].object_end")
                .unwrap()
                .span
                .byte_range(),
            tag.len() - 6..tag.len() - 3
        );
        assert!(tree.find_by_path("value[1].property[2]").is_none());
        let FLVTagBody::Script { value } = report.parsed.unwrap().body_with_filter.body else {
            panic!()
        };
        assert_eq!(value[1], value[2]);
        let FLVTagBody::Script { value: plain } =
            FLVTag::decode_exact(tag).unwrap().body_with_filter.body
        else {
            panic!()
        };
        assert_eq!(value, plain);
    }

    #[test]
    fn script_errors_keep_inspection_prefix_and_tolerant_playback() {
        let tag = script_tag(b"\x02\0\x01x\x03\0\x01n\0\x40\x01");
        let report = FLVTag::inspect_bytes(tag.clone());
        let FLVTagBody::Script { value: inspected } = report.parsed.unwrap().body_with_filter.body
        else {
            panic!()
        };
        assert_eq!(inspected, vec![Value::String("x".to_owned())]);
        let number = report
            .tree
            .find_by_path("value[1].property[0].number")
            .unwrap();
        assert_eq!(number.status, NodeStatus::Truncated);
        assert_eq!(number.span.byte_range(), tag.len() - 2..tag.len());
        let FLVTagBody::Script { value } = FLVTag::decode_exact(tag).unwrap().body_with_filter.body
        else {
            panic!()
        };
        assert_eq!(value, vec![Value::String("x".to_owned())]);

        let unknown = FLVTag::inspect_bytes(script_tag(b"\xfftail"));
        assert!(
            matches!(unknown.parsed.unwrap().body_with_filter.body, FLVTagBody::Script { value } if value.is_empty())
        );
        assert_eq!(
            unknown
                .tree
                .find_by_path("script_data.unparsed")
                .unwrap()
                .span
                .byte_range(),
            12..16
        );
    }
}
