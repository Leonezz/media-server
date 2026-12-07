use wire_codec::{ByteWriter, WireEncode};

use crate::{
    errors::FLVError,
    tag::{
        audio_tag_header::AudioTagHeader,
        flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
        video_tag_header::VideoTagHeader,
    },
};

use super::{FLVTagHeader, FLVTagType};

impl WireEncode for FLVTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let mut byte: u8 = 0;
        if self.filter_enabled {
            byte = 0b0010_0000;
        }
        byte |= <FLVTagType as Into<u8>>::into(self.tag_type);
        writer.write_u8(byte);
        writer.write_u24_be(self.data_size)?;
        writer.write_u24_be(self.timestamp & 0x00FF_FFFF)?;
        writer.write_u8(((self.timestamp >> 24) & 0xFF) as u8);
        writer.write_u24_be(0)?;
        Ok(())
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
                    AudioTagHeader::Enhanced(_ex_header) => {
                        todo!()
                    }
                }
                writer.write_slice(body);
            }
            FLVTagBody::Video { header, body } => {
                match header {
                    VideoTagHeader::Legacy(header) => header.encode(writer)?,
                    VideoTagHeader::Enhanced(_ex_header) => {
                        todo!()
                    }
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
                    AudioTagHeader::Enhanced(_) => 8,
                };
                h_len + body.len()
            }
            FLVTagBody::Video { header, body } => {
                let h_len = match header {
                    VideoTagHeader::Legacy(h) => h.encoded_size_hint(),
                    VideoTagHeader::Enhanced(_) => 8,
                };
                h_len + body.len()
            }
            FLVTagBody::Script { .. } => 128,
        }
    }
}
