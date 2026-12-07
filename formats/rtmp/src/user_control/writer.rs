use wire_codec::{ByteWriter, WireEncode};

use crate::chunk::errors::ChunkMessageError;

use super::{UserControlEvent, UserControlEventType};

impl WireEncode for UserControlEvent {
    type Error = ChunkMessageError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            UserControlEvent::StreamBegin { stream_id } => {
                writer.write_u16_be(UserControlEventType::StreamBegin.into());
                writer.write_u32_be(*stream_id);
                Ok(())
            }
            UserControlEvent::StreamEOF { stream_id } => {
                writer.write_u16_be(UserControlEventType::StreamEOF.into());
                writer.write_u32_be(*stream_id);
                Ok(())
            }
            UserControlEvent::StreamDry { stream_id } => {
                writer.write_u16_be(UserControlEventType::StreamDry.into());
                writer.write_u32_be(*stream_id);
                Ok(())
            }
            UserControlEvent::SetBufferLength {
                stream_id,
                buffer_length,
            } => {
                writer.write_u16_be(UserControlEventType::SetBufferLength.into());
                writer.write_u32_be(*stream_id);
                writer.write_u32_be(*buffer_length);
                Ok(())
            }
            UserControlEvent::StreamIdsRecorded { stream_id } => {
                writer.write_u16_be(UserControlEventType::StreamIdsRecorded.into());
                writer.write_u32_be(*stream_id);
                Ok(())
            }
            UserControlEvent::PingRequest { timestamp } => {
                writer.write_u16_be(UserControlEventType::PingRequest.into());
                writer.write_u32_be(*timestamp);
                Ok(())
            }
            UserControlEvent::PingResponse { timestamp } => {
                writer.write_u16_be(UserControlEventType::PingResponse.into());
                writer.write_u32_be(*timestamp);
                Ok(())
            }
        }
    }

    fn encoded_size_hint(&self) -> usize {
        match self {
            UserControlEvent::SetBufferLength { .. } => 10,
            _ => 6,
        }
    }
}
