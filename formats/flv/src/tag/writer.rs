use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::{FLVTag, flv_tag_header::FLVTagHeader};

impl WireEncode for FLVTag {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            self.tag_header.encode_flags(writer);
            writer.try_with_u24_be_len_excluding(7, |writer| {
                self.tag_header.encode_suffix(writer)?;
                self.body_with_filter.encode(writer)
            })?;
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        FLVTagHeader::LEN + self.body_with_filter.encoded_size_hint()
    }
}
