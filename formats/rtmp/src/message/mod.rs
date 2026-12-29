use std::fmt::Debug;

use bytes::Bytes;
use wire_codec::WireSchema;

use crate::{
    chunk::errors::ChunkMessageError,
    commands::{RtmpC2SCommands, RtmpS2CCommands},
};

// difference between rtmp message and rtmp chunk stream message:
/// https://stackoverflow.com/questions/59709461/difference-between-chunk-message-header-and-message-header-in-rtmp
/// https://www.youtube.com/watch?v=AoRepm5ks80&t=1279s
pub mod consts;
pub mod errors;
pub mod reader;
pub mod writer;

// @see: 6.1.1. Message Header
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | Message Type  |                 Payload length                |
/// |   (1 byte)    |                    (3 bytes)                  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                            Timestamp                          |
/// |                            (4 bytes)                          |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                   Stream ID                   |
/// |                   (3 bytes)                   |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///
/// turns out this header is not used is chunk stream
/// #[derive(Debug)]
/// pub struct RtmpMessageHeader {
///     pub message_type: RtmpMessageType, // 1 byte, should be the same as message_type_id in chunk message header ?
///     pub payload_length: u32,           // 3 bytes
///     pub timestamp: u32,                // 4 bytes
///     pub stream_id: u32,                // 3 bytes
/// }
///
/// #[derive(Debug)]
/// pub struct RtmpMessage {
///     pub header: RtmpMessageHeader,
///     pub message: RtmpUserMessageBody,
/// }
///
#[derive(WireSchema)]
#[wire(name = "rtmp_user_message_body", spec = media_standards::ADOBE_RTMP, syntax = "7.1")]
#[wire_scope(
    payload,
    doc = "Message body bounded by the byte length declared in the RTMP chunk message header."
)]
#[wire_scope(
    command,
    doc = "AMF0 or AMF3 command payload decoded as a client-to-server or server-to-client RTMP command message."
)]
#[wire_transient(
    metadata,
    domain = Opaque,
    doc = "Raw AMF0 or AMF3 data message payload bytes carrying stream metadata or cue points."
)]
#[wire_transient(
    audio,
    domain = Opaque,
    doc = "Raw audio message payload bytes carrying FLV-formatted audio data."
)]
#[wire_transient(
    video,
    domain = Opaque,
    doc = "Raw video message payload bytes carrying FLV-formatted video data."
)]
#[wire_transient(
    aggregate,
    domain = Opaque,
    doc = "Raw aggregate message payload bytes bundling multiple timestamped sub-messages."
)]
pub enum RtmpUserMessageBody {
    C2SCommand(RtmpC2SCommands),
    S2Command(RtmpS2CCommands),
    MetaData { payload: Bytes },
    SharedObject(/*TODO */),
    Audio { payload: Bytes },
    Video { payload: Bytes },
    Aggregate { payload: Bytes },
}

impl Debug for RtmpUserMessageBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::C2SCommand(command) => f.write_str(format!("C2SCommand: {:?}", command).as_str()),
            Self::S2Command(command) => f.write_str(format!("S2CCommand: {:?}", command).as_str()),
            Self::MetaData { payload } => {
                f.write_str(format!("Meta, payload length: {:?}", payload.len()).as_str())
            }
            Self::SharedObject() => f.write_str("shared object"),
            Self::Aggregate { payload } => {
                f.write_str(format!("Aggregate, length: {}", payload.len()).as_str())
            }
            Self::Audio { payload } => {
                f.write_str(format!("Audio, length: {}", payload.len()).as_str())
            }
            Self::Video { payload } => {
                f.write_str(format!("Video, length: {}", payload.len()).as_str())
            }
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpMessageType {
    AMF3Command = 17,
    AMF0Command = 20,
    AMF3Data = 15,
    AMF0Data = 18,
    AMF3SharedObject = 16,
    AMF0SharedObject = 19,
    Audio = 8,
    Video = 9,
    Aggregate = 22,
}

impl From<RtmpMessageType> for u8 {
    fn from(value: RtmpMessageType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for RtmpMessageType {
    type Error = ChunkMessageError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            17 => Ok(RtmpMessageType::AMF3Command),
            20 => Ok(RtmpMessageType::AMF0Command),
            15 => Ok(RtmpMessageType::AMF3Data),
            18 => Ok(RtmpMessageType::AMF0Data),
            16 => Ok(RtmpMessageType::AMF3SharedObject),
            19 => Ok(RtmpMessageType::AMF0SharedObject),
            8 => Ok(RtmpMessageType::Audio),
            9 => Ok(RtmpMessageType::Video),
            22 => Ok(RtmpMessageType::Aggregate),
            _ => Err(ChunkMessageError::UnknownMessageType { type_id: value }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkBasicHeader, ChunkMessageCommonHeader};
    use amf_formats::Version;
    use wire_codec::{WireEncodeWith, WireInspectWith};

    #[test]
    fn only_uninterpreted_message_bodies_count_as_opaque() {
        // AMF 0 string "createStream", transaction number 2, null command object.
        let raw = b"\x02\0\x0ccreateStream\0\x40\0\0\0\0\0\0\0\x05";
        let mut header = ChunkMessageCommonHeader {
            basic_header: ChunkBasicHeader::new(0, 3).unwrap(),
            timestamp: 0,
            message_type_id: RtmpMessageType::AMF0Command.into(),
            message_length: raw.len() as u32,
            message_stream_id: 0,
            extended_timestamp_enabled: false,
        };
        let command = RtmpUserMessageBody::inspect_slice_with(raw, (Version::Amf0, true, &header));
        assert!(matches!(
            command.parsed,
            Ok(RtmpUserMessageBody::C2SCommand(
                RtmpC2SCommands::CreateStream(_)
            ))
        ));
        assert_eq!(command.tree.coverage().opaque_ranges, 0);
        let marker = command
            .tree
            .find_by_path("payload.command.amf0.marker")
            .unwrap();
        assert_eq!(marker.value_info().unwrap().label, "String");

        header.message_type_id = RtmpMessageType::AMF0Data.into();
        let data = RtmpUserMessageBody::inspect_slice_with(raw, (Version::Amf0, true, &header));
        assert_eq!(
            data.parsed
                .unwrap()
                .encode_with_to_bytes(Version::Amf0)
                .unwrap()
                .as_ref(),
            raw
        );
        assert_eq!(data.tree.coverage().opaque_ranges, 1);
        let payload = data.tree.find_by_path("payload.metadata").unwrap();
        assert!(payload.is_opaque());
        assert_eq!(payload.span.byte_range(), 0..raw.len());
    }
}
