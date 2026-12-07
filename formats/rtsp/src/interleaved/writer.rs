use wire_codec::{ByteWriter, WireEncode};

use crate::errors::RtspMessageError;

use super::{DOLLAR_SIGN, RtspInterleavedPacket};

impl WireEncode for RtspInterleavedPacket {
    type Error = RtspMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let len = u16::try_from(self.payload.len())
            .map_err(|_| RtspMessageError::InvalidInterleavedDataLength(self.payload.len()))?;
        writer.write_u8(DOLLAR_SIGN);
        writer.write_u8(self.channel_id);
        writer.write_u16_be(len);
        writer.write_slice(&self.payload);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
