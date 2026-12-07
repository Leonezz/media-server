use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::{FLVTag, flv_tag_header::FLVTagHeader, flv_tag_header::FLVTagType};

impl WireEncode for FLVTag {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let mut byte: u8 = 0;
        if self.tag_header.filter_enabled {
            byte = 0b0010_0000;
        }
        byte |= <FLVTagType as Into<u8>>::into(self.tag_header.tag_type);
        writer.write_u8(byte);
        let data_size_slot = writer.reserve_u24_be();
        writer.write_u24_be(self.tag_header.timestamp & 0x00FF_FFFF)?;
        writer.write_u8(((self.tag_header.timestamp >> 24) & 0xFF) as u8);
        writer.write_u24_be(0)?;

        let body_start = writer.len();
        self.body_with_filter.encode(writer)?;
        let actual_data_size = (writer.len() - body_start) as u32;
        writer.patch_u24_be(data_size_slot, actual_data_size)?;
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        FLVTagHeader::LEN + self.body_with_filter.encoded_size_hint()
    }
}
