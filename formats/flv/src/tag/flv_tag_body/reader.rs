use tokio_util::{bytes::Buf, either::Either};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
    WireSchema,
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

#[derive(WireSchema)]
#[wire(name = "flv_filter")]
#[wire_scope(encryption_header)]
#[wire_scope(filter_params)]
struct FilterSchema;

impl WireInspect for Filter {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &FilterSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &FilterSchema::F;
        let tag_header = cursor.scope(f.encryption_header, EncryptionTagHeader::decode_wire)?;
        let filter_params = cursor.sub_bytes(
            f.filter_params,
            tag_header.length as usize,
            |sub| match tag_header.filter_name.as_str() {
                "Encryption" => Ok(Either::Left(EncryptionFilterParams::decode_wire(sub)?)),
                "SE" => Ok(Either::Right(SelectiveEncryptionFilterParams::decode_wire(
                    sub,
                )?)),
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

#[derive(WireSchema)]
#[wire(name = "flv_tag_body_with_filter")]
#[wire_scope(filter)]
#[wire_scope(body)]
#[wire_transient(payload)]
#[wire_transient(script_data)]
struct FLVTagBodyWithFilterSchema;

impl WireInspectWith<&FLVTagHeader> for FLVTagBodyWithFilter {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &FLVTagBodyWithFilterSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: &FLVTagHeader,
    ) -> Result<Self, Self::Error> {
        let f = &FLVTagBodyWithFilterSchema::F;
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
                    let bytes = sub.remaining_bytes(f.script_data);
                    let mut r = ByteReader::new(bytes);
                    let value = amf_formats::amf0::Value::read_all(&mut r)?;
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
