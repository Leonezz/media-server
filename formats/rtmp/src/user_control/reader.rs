use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode};

use crate::chunk::errors::ChunkMessageError;

use super::{UserControlEvent, UserControlEventType};

impl WireDecode for UserControlEvent {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let event_type = reader.read_u16_be()?;
        let event_type: UserControlEventType = event_type.try_into()?;
        match event_type {
            UserControlEventType::StreamBegin => Ok(UserControlEvent::StreamBegin {
                stream_id: reader.read_u32_be()?,
            }),
            UserControlEventType::StreamEOF => Ok(UserControlEvent::StreamEOF {
                stream_id: reader.read_u32_be()?,
            }),
            UserControlEventType::SetBufferLength => Ok(UserControlEvent::SetBufferLength {
                stream_id: reader.read_u32_be()?,
                buffer_length: reader.read_u32_be()?,
            }),
            UserControlEventType::StreamDry => Ok(UserControlEvent::StreamDry {
                stream_id: reader.read_u32_be()?,
            }),
            UserControlEventType::StreamIdsRecorded => Ok(UserControlEvent::StreamIdsRecorded {
                stream_id: reader.read_u32_be()?,
            }),
            UserControlEventType::PingRequest => Ok(UserControlEvent::PingRequest {
                timestamp: reader.read_u32_be()?,
            }),
            UserControlEventType::PingResponse => Ok(UserControlEvent::PingResponse {
                timestamp: reader.read_u32_be()?,
            }),
        }
    }
}
