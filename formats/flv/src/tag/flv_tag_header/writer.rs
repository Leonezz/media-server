use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::FLVError,
    tag::{
        audio_tag_header::AudioTagHeader,
        flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
        video_tag_header::VideoTagHeader,
    },
};

use super::FLVTagHeader;

impl FLVTagHeader {
    pub(in crate::tag) fn encode_flags(&self, writer: &mut ByteWriter<'_>) {
        let ty: u8 = self.tag_type.into();
        writer.write_u8(ty | (u8::from(self.filter_enabled) << 5));
    }

    pub(in crate::tag) fn encode_suffix(
        &self,
        writer: &mut ByteWriter<'_>,
    ) -> Result<(), FLVError> {
        writer.write_u24_be(self.timestamp & 0x00FF_FFFF)?;
        writer.write_u8((self.timestamp >> 24) as u8);
        writer.write_u24_be(0)?;
        Ok(())
    }
}

impl WireEncode for FLVTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            self.encode_flags(writer);
            writer.write_u24_be(self.data_size)?;
            self.encode_suffix(writer)
        })
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

impl WireEncode for FLVTagBodyWithFilter {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if let Some(filter) = &self.filter {
            filter.encode(writer)?;
        }
        match &self.body {
            FLVTagBody::Audio { header, body } => {
                match header {
                    AudioTagHeader::Legacy(header) => header.encode(writer)?,
                    AudioTagHeader::Enhanced(ex_header) => ex_header.encode(writer)?,
                }
                writer.write_slice(body);
            }
            FLVTagBody::Video { header, body } => {
                match header {
                    VideoTagHeader::Legacy(header) => header.encode(writer)?,
                    VideoTagHeader::Enhanced(ex_header) => ex_header.encode(writer)?,
                }
                writer.write_slice(body);
            }
            FLVTagBody::Script { value } => {
                for item in value {
                    item.encode(writer)?;
                }
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        match &self.body {
            FLVTagBody::Audio { header, body } => {
                let h_len = match header {
                    AudioTagHeader::Legacy(h) => h.encoded_size_hint(),
                    AudioTagHeader::Enhanced(h) => h.encoded_size_hint(),
                };
                h_len + body.len()
            }
            FLVTagBody::Video { header, body } => {
                let h_len = match header {
                    VideoTagHeader::Legacy(h) => h.encoded_size_hint(),
                    VideoTagHeader::Enhanced(h) => h.encoded_size_hint(),
                };
                h_len + body.len()
            }
            FLVTagBody::Script { value } => value
                .iter()
                .map(amf_formats::amf0::Value::encoded_len)
                .sum(),
        }
    }
}
