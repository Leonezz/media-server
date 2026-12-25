//! @see: 7.1.7. User Control Message Events
use wire_codec::WireSchema;

use crate::chunk::errors::ChunkMessageError;

pub mod consts;
mod errors;
pub mod reader;
pub mod writer;

#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_user_control_event", spec = media_standards::ADOBE_RTMP, syntax = "7.1.7")]
#[wire_transient(
    event_type,
    doc = "Big-endian 16-bit User Control event type discriminator (0 StreamBegin, 1 StreamEOF, 2 StreamDry, 3 SetBufferLength, 4 StreamIsRecorded, 6 PingRequest, 7 PingResponse)."
)]
#[wire_transient(
    stream_id,
    doc = "Big-endian 32-bit message stream ID carried by StreamBegin (0), StreamEOF (1), StreamDry (2), SetBufferLength (3), and StreamIsRecorded (4)."
)]
#[wire_transient(
    buffer_length,
    doc = "Big-endian 32-bit client buffer duration in milliseconds carried by SetBufferLength (event_type 3)."
)]
#[wire_transient(
    timestamp,
    doc = "Big-endian 32-bit local timestamp in milliseconds sent in PingRequest (6) and echoed in PingResponse (7)."
)]
pub enum UserControlEvent {
    StreamBegin {
        stream_id: u32,
    },
    StreamEOF {
        stream_id: u32,
    },
    StreamDry {
        stream_id: u32,
    },
    SetBufferLength {
        stream_id: u32,     // first 4 bytes in the event payload
        buffer_length: u32, // buffer length in millis
    },
    StreamIdsRecorded {
        stream_id: u32,
    },
    PingRequest {
        timestamp: u32,
    },
    PingResponse {
        timestamp: u32,
    },
}

#[repr(u16)]
#[derive(Debug)]
pub enum UserControlEventType {
    StreamBegin = 0,
    StreamEOF = 1,
    StreamDry = 2,
    SetBufferLength = 3,
    StreamIdsRecorded = 4,
    PingRequest = 6,
    PingResponse = 7,
}

impl From<UserControlEventType> for u16 {
    fn from(value: UserControlEventType) -> Self {
        value as u16
    }
}

impl TryFrom<u16> for UserControlEventType {
    type Error = ChunkMessageError;
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(UserControlEventType::StreamBegin),
            1 => Ok(UserControlEventType::StreamEOF),
            2 => Ok(UserControlEventType::StreamDry),
            3 => Ok(UserControlEventType::SetBufferLength),
            4 => Ok(UserControlEventType::StreamIdsRecorded),
            6 => Ok(UserControlEventType::PingRequest),
            7 => Ok(UserControlEventType::PingResponse),
            _ => Err(ChunkMessageError::UnknownEventType(value)),
        }
    }
}
