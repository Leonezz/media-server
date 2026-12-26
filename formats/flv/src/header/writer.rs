use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::FLVHeader;

impl WireEncode for FLVHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.flv_marker);
        writer.write_u8(self.flv_version);

        let mut byte: u8 = 0;
        byte |= (self.has_audio as u8) << 2;
        byte |= self.has_video as u8;

        writer.write_u8(byte);
        writer.write_u32_be(self.data_offset);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}
