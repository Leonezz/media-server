use wire_codec::{ByteWriter, WireEncode};

use crate::chunk::errors::ChunkMessageError;

use super::{
    AbortMessage, Acknowledgement, ProtocolControlMessage, SetChunkSize, SetPeerBandwidth,
    WindowAckSize, consts::MAX_CHUNK_SIZE,
};

impl WireEncode for ProtocolControlMessage {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            ProtocolControlMessage::SetChunkSize(m) => m.encode(writer),
            ProtocolControlMessage::Abort(m) => m.encode(writer),
            ProtocolControlMessage::Ack(m) => m.encode(writer),
            ProtocolControlMessage::WindowAckSize(m) => m.encode(writer),
            ProtocolControlMessage::SetPeerBandwidth(m) => m.encode(writer),
        }
    }

    fn encoded_size_hint(&self) -> usize {
        match self {
            ProtocolControlMessage::SetPeerBandwidth(_) => 5,
            _ => 4,
        }
    }
}

impl WireEncode for SetChunkSize {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if (self.chunk_size as i32) < 0 {
            return Err(ChunkMessageError::InvalidMessage(
                "invalid set chunk size message, the first bit of chunk size is not 0".to_owned(),
            ));
        }

        writer.write_u32_be(self.chunk_size.min(MAX_CHUNK_SIZE));
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        4
    }
}

impl WireEncode for AbortMessage {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.chunk_stream_id);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        4
    }
}

impl WireEncode for Acknowledgement {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.sequence_number);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        4
    }
}

impl WireEncode for WindowAckSize {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.size);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        4
    }
}

impl WireEncode for SetPeerBandwidth {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.size);
        writer.write_u8(self.limit_type as u8);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        5
    }
}
