use tokio_util::{bytes::Buf, either::Either};
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};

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

impl WireDecode for Filter {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let tag_header = EncryptionTagHeader::decode(reader)?;
        let mut sub_reader = reader.split_sub_reader(tag_header.length as usize)?;
        let filter_params = match tag_header.filter_name.as_str() {
            "Encryption" => Either::Left(EncryptionFilterParams::decode(&mut sub_reader)?),
            "SE" => Either::Right(SelectiveEncryptionFilterParams::decode(&mut sub_reader)?),
            name => {
                return Err(FLVError::UnexpectedValue(format!(
                    "expect Encryption or SE for filter name, got {} instead",
                    name
                )));
            }
        };

        Ok(Filter {
            encryption_header: tag_header,
            filter_params: FilterParams { filter_params },
        })
    }
}

impl WireDecodeWith<&FLVTagHeader> for FLVTagBodyWithFilter {
    type Error = FLVError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: &FLVTagHeader,
    ) -> Result<Self, Self::Error> {
        // Zero-copy bounded sub-reader over the exact FLV tag payload!
        let mut sub_reader = reader.split_sub_reader(header.data_size as usize)?;

        let filter = if !header.filter_enabled {
            None
        } else {
            Some(Filter::decode(&mut sub_reader)?)
        };

        match header.tag_type {
            FLVTagType::Audio => {
                let tag_header = AudioTagHeader::decode(&mut sub_reader)?;
                let body = sub_reader.read_remaining_bytes();

                Ok(FLVTagBodyWithFilter {
                    filter,
                    body: FLVTagBody::Audio {
                        header: tag_header,
                        body,
                    },
                })
            }
            FLVTagType::Video => {
                let tag_header = VideoTagHeader::decode(&mut sub_reader)?;
                let body = sub_reader.read_remaining_bytes();

                Ok(FLVTagBodyWithFilter {
                    filter,
                    body: FLVTagBody::Video {
                        header: tag_header,
                        body,
                    },
                })
            }
            FLVTagType::Script => Ok(FLVTagBodyWithFilter {
                filter,
                body: FLVTagBody::Script {
                    value: amf_formats::amf0::Value::read_all(&mut sub_reader)?,
                },
            }),
        }
    }
}
