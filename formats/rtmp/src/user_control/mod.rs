//! @see: 7.1.7. User Control Message Events
use wire_codec::{InspectLabel, WireSchema};

use crate::chunk::errors::ChunkMessageError;

pub mod consts;
mod errors;
pub mod reader;
pub mod writer;

#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_user_control_event", spec = media_standards::ADOBE_RTMP, syntax = "7.1.7")]
#[wire_transient(
    event_type,
    values = UserControlEventType,
    doc = "Big-endian 16-bit event type selecting the User Control payload."
)]
#[wire_transient(
    stream_id,
    domain = Identifier,
    doc = "Big-endian 32-bit message stream ID carried by StreamBegin (0), StreamEOF (1), StreamDry (2), SetBufferLength (3), and StreamIsRecorded (4)."
)]
#[wire_transient(
    buffer_length,
    domain = Numeric,
    unit = "ms",
    doc = "Big-endian 32-bit client buffer duration in milliseconds carried by SetBufferLength (event_type 3)."
)]
#[wire_transient(
    timestamp,
    domain = Numeric,
    unit = "ms",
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
#[derive(Debug, InspectLabel)]
#[inspect(table = "rtmp.user_control_event_type", spec = media_standards::ADOBE_RTMP, clause = "7.1.7")]
pub enum UserControlEventType {
    /// The server starts sending media for the indicated stream.
    StreamBegin = 0,
    /// The stream has reached its end.
    StreamEOF = 1,
    /// The server has no more stream data queued for transmission.
    StreamDry = 2,
    /// The client reports the buffer duration for this stream.
    SetBufferLength = 3,
    /// The server identifies a recorded stream.
    #[inspect(label = "StreamIsRecorded")]
    StreamIdsRecorded = 4,
    /// The server requests an echo of its timestamp to check the connection.
    PingRequest = 6,
    /// The client echoes the timestamp from a PingRequest.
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

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{
        BitHit, BitPos, NodeStatus, SyntaxValue, WireDecode, WireEncode, WireInspect,
    };

    #[test]
    fn event_codes_are_big_endian_and_require_both_bytes() {
        let raw = b"\0\x03\0\0\0\x07\0\0\x03\xe8";
        let report = UserControlEvent::inspect_slice(raw);
        for event in [
            report.parsed.unwrap(),
            UserControlEvent::decode_exact(&raw[..]).unwrap(),
        ] {
            assert!(matches!(
                event,
                UserControlEvent::SetBufferLength {
                    stream_id: 7,
                    buffer_length: 1000
                }
            ));
            assert_eq!(event.encode_to_vec().unwrap(), raw);
        }
        let node = report.tree.find_by_path("event_type").unwrap();
        assert_eq!(node.span.byte_range(), 0..2);
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(1)),
            BitHit::Node(node.id)
        );
        assert_eq!(node.value_info().unwrap().label, "SetBufferLength");
        let table = node.desc.semantics.values.unwrap();
        assert_eq!(table.lookup(4).unwrap().label, "StreamIsRecorded");
        assert_eq!(table.lookup(6).unwrap().label, "PingRequest");
        let gap = UserControlEvent::inspect_slice(&[0, 5]);
        assert!(matches!(
            gap.parsed,
            Err(ChunkMessageError::UnknownEventType(5))
        ));
        let unknown = gap.tree.find_by_path("event_type").unwrap();
        assert_eq!(unknown.value, SyntaxValue::UInt(5));
        assert!(unknown.value_info().is_none());
        let short = UserControlEvent::inspect_slice(&raw[..1]);
        assert!(short.parsed.is_err());
        let partial = short.tree.find_by_path("event_type").unwrap();
        assert_eq!(partial.status, NodeStatus::Truncated);
        assert!(partial.value_info().is_none());
    }
}
