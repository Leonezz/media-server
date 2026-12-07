use wire_codec::{ByteWriter, WireEncode};

use crate::{errors::H264CodecError, nalu::NalUnit};

impl WireEncode for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.header.into());
        writer.write_slice(&self.body);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
