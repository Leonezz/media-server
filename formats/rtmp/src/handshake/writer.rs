use wire_codec::{ByteWriter, WireEncode};

use super::{C0S0Packet, C1S1Packet, C2S2Packet, errors::HandshakeError};

impl WireEncode for C0S0Packet {
    type Error = HandshakeError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.version.into());
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        1
    }
}

impl WireEncode for C1S1Packet {
    type Error = HandshakeError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.timestamp.as_millis() as u32);
        writer.write_u32_be(self.zeros);
        writer.write_slice(&self.random_bytes);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        1536
    }
}

impl WireEncode for C2S2Packet {
    type Error = HandshakeError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.timestamp.as_millis() as u32);
        writer.write_u32_be(self.timestamp2.as_millis() as u32);
        writer.write_slice(&self.random_echo);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        1536
    }
}
