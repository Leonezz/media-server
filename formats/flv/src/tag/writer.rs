use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::{FLVTag, flv_tag_header::FLVTagHeader};

impl WireEncode for FLVTag {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let data_size_slot = self.tag_header.encode_with_data_size_slot(writer)?;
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
