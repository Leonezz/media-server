use wire_codec::{ByteWriter, U24BeSlot, WireEncode};

use crate::{
    errors::FLVError,
    tag::{
        audio_tag_header::AudioTagHeader,
        flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
        video_tag_header::VideoTagHeader,
    },
};

use super::{FLVTagHeader, FLVTagType};

impl FLVTagHeader {
    /// Write the 11-byte FLV tag header while reserving the 24-bit `data_size` slot for single-pass backpatching.
    pub fn encode_with_data_size_slot(
        &self,
        writer: &mut ByteWriter<'_>,
    ) -> Result<U24BeSlot, FLVError> {
        let mut byte: u8 = 0;
        if self.filter_enabled {
            byte = 0b0010_0000;
        }
        byte |= <FLVTagType as Into<u8>>::into(self.tag_type);
        writer.write_u8(byte);
        let data_size_slot = writer.reserve_u24_be();
        writer.write_u24_be(self.timestamp & 0x00FF_FFFF)?;
        writer.write_u8(((self.timestamp >> 24) & 0xFF) as u8);
        writer.write_u24_be(0)?;
        Ok(data_size_slot)
    }
}

impl WireEncode for FLVTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let data_size_slot = self.encode_with_data_size_slot(writer)?;
        writer.patch_u24_be(data_size_slot, self.data_size)?;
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
            FLVTagBody::Script { value } => value
                .iter()
                .map(amf_formats::amf0::Value::encoded_len)
                .sum(),
        }
    }
}
