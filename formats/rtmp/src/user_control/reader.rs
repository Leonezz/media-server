use tokio_util::bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect, WireSchema};

use crate::chunk::errors::ChunkMessageError;

use super::{UserControlEvent, UserControlEventType};

#[derive(WireSchema)]
#[wire(name = "rtmp_user_control_event")]
#[wire_transient(event_type)]
#[wire_transient(stream_id)]
#[wire_transient(buffer_length)]
#[wire_transient(timestamp)]
struct UserControlEventSchema;

impl WireInspect for UserControlEvent {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &UserControlEventSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &UserControlEventSchema::F;
        let event_type = cursor.u16_be(f.event_type)?;
        let event_type: UserControlEventType = event_type.try_into()?;
        match event_type {
            UserControlEventType::StreamBegin => Ok(UserControlEvent::StreamBegin {
                stream_id: cursor.u32_be(f.stream_id)?,
            }),
            UserControlEventType::StreamEOF => Ok(UserControlEvent::StreamEOF {
                stream_id: cursor.u32_be(f.stream_id)?,
            }),
            UserControlEventType::SetBufferLength => Ok(UserControlEvent::SetBufferLength {
                stream_id: cursor.u32_be(f.stream_id)?,
                buffer_length: cursor.u32_be(f.buffer_length)?,
            }),
            UserControlEventType::StreamDry => Ok(UserControlEvent::StreamDry {
                stream_id: cursor.u32_be(f.stream_id)?,
            }),
            UserControlEventType::StreamIdsRecorded => Ok(UserControlEvent::StreamIdsRecorded {
                stream_id: cursor.u32_be(f.stream_id)?,
            }),
            UserControlEventType::PingRequest => Ok(UserControlEvent::PingRequest {
                timestamp: cursor.u32_be(f.timestamp)?,
            }),
            UserControlEventType::PingResponse => Ok(UserControlEvent::PingResponse {
                timestamp: cursor.u32_be(f.timestamp)?,
            }),
        }
    }
}

impl WireDecode for UserControlEvent {
    type Error = ChunkMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
