use wire_codec::{InspectLabel, WireSchema};

use crate::chunk::{consts::MAX_MESSAGE_LENGTH, errors::ChunkMessageError};

pub mod consts;
pub mod errors;
pub mod reader;
pub mod writer;

/// A valid RTMP chunk-size declaration (RTMP §5.4.1). The wire value
/// can exceed the 24-bit message length, even though a payload cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSize(u32);

impl wire_codec::InspectLabel for ChunkSize {}

impl ChunkSize {
    /// Size used in either direction before the first Set Chunk Size.
    pub const INITIAL: Self = Self(128);

    pub const fn get(self) -> u32 {
        self.0
    }

    /// Maximum number of message bytes in one chunk.
    pub fn effective(self) -> usize {
        (self.0 as usize).min(MAX_MESSAGE_LENGTH)
    }
}

impl TryFrom<u32> for ChunkSize {
    type Error = ChunkMessageError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if !(1..=consts::MAX_CHUNK_SIZE).contains(&value) {
            return Err(ChunkMessageError::InvalidChunkSize(value));
        }
        Ok(Self(value))
    }
}

// @see: 5.4.1. Set Chunk Size (1)
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |0|                     chunk size (31 bits)                    |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///         Payload for the "Set Chunk Size" protocol message
#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_set_chunk_size", spec = media_standards::ADOBE_RTMP, syntax = "5.4.1")]
pub struct SetChunkSize {
    /// Maximum chunk payload in bytes, from 1 to 0x7FFFFFFF. The high bit is reserved as zero.
    #[wire(
        domain = Numeric,
        unit = "bytes",
        note = "Values above 0xFFFFFF are equivalent because a chunk cannot exceed the message length."
    )]
    pub chunk_size: ChunkSize,
}

// @see: 5.4.2. Abort Message (2)
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                   chunk stream id (32 bits)                   |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///         Payload for the "Abort Message" protocol message
#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_abort_message", spec = media_standards::ADOBE_RTMP, syntax = "5.4.2")]
pub struct AbortMessage {
    /// Big-endian 32-bit chunk stream ID whose partially received message the peer must discard.
    #[wire(domain = Identifier)]
    pub chunk_stream_id: u32,
}

// @see: 5.4.3. Acknowledgement (3)
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                   sequence number (4 bytes)                   |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        Payload for the "Acknowledgement" protocol message
#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_acknowledgement", spec = media_standards::ADOBE_RTMP, syntax = "5.4.3")]
pub struct Acknowledgement {
    /// Cumulative bytes received by the peer sending the acknowledgement, modulo 2^32.
    #[wire(domain = Numeric, unit = "bytes")]
    pub sequence_number: u32,
}

// @see: 5.4.4. Window Acknowledgement Size (5)
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |             Acknowledgement Window size (4 bytes)             |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///  Payload for the "Window Acknowledgement Size" protocol message
#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_window_ack_size", spec = media_standards::ADOBE_RTMP, syntax = "5.4.4")]
pub struct WindowAckSize {
    /// Big-endian 32-bit byte interval after which the peer must send an Acknowledgement message.
    #[wire(domain = Numeric, unit = "bytes")]
    pub size: u32,
}

#[repr(u8)]
#[derive(Debug)]
pub enum ProtocolControlMessageType {
    SetChunkSize = 1,
    Abort = 2,
    Acknowledgement = 3,
    WindowAckSize = 5,
    SetPeerBandwidth = 6,
}

impl From<ProtocolControlMessageType> for u8 {
    fn from(value: ProtocolControlMessageType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for ProtocolControlMessageType {
    type Error = ChunkMessageError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(ProtocolControlMessageType::SetChunkSize),
            2 => Ok(ProtocolControlMessageType::Abort),
            3 => Ok(ProtocolControlMessageType::Acknowledgement),
            5 => Ok(ProtocolControlMessageType::WindowAckSize),
            6 => Ok(ProtocolControlMessageType::SetPeerBandwidth),
            _ => Err(ChunkMessageError::UnknownMessageType { type_id: value }),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "rtmp.bandwidth_limit_type", spec = media_standards::ADOBE_RTMP, clause = "5.4.5")]
pub enum SetPeerBandWidthLimitType {
    /// Apply the announced output window.
    Hard = 0,
    /// Use the smaller of the announced window and the current limit.
    Soft = 1,
    /// Apply a hard limit if the previous type was Hard, otherwise ignore this update.
    Dynamic = 2,
}

impl TryFrom<u8> for SetPeerBandWidthLimitType {
    type Error = ChunkMessageError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(SetPeerBandWidthLimitType::Hard),
            1 => Ok(SetPeerBandWidthLimitType::Soft),
            2 => Ok(SetPeerBandWidthLimitType::Dynamic),
            _ => Err(ChunkMessageError::InvalidBandwidthLimit(value)),
        }
    }
}

// @see: 5.4.5. Set Peer Bandwidth (6)
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                  Acknowledgement Window size                  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |  Limit Type   |
/// +-+-+-+-+-+-+-+-+
///       Payload for the "Set Peer Bandwidth" protocol message
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_set_peer_bandwidth", spec = media_standards::ADOBE_RTMP, syntax = "5.4.5")]
pub struct SetPeerBandwidth {
    /// Big-endian 32-bit output bandwidth window size in bytes requested for the peer.
    #[wire(domain = Numeric, unit = "bytes")]
    pub size: u32,
    /// 1-byte rule governing how the peer applies size (0 = Hard, 1 = Soft, 2 = Dynamic).
    #[wire(values = SetPeerBandWidthLimitType)]
    pub limit_type: SetPeerBandWidthLimitType,
}

#[derive(Debug, WireSchema)]
#[wire(name = "rtmp_protocol_control_message", spec = media_standards::ADOBE_RTMP, syntax = "5.4")]
#[wire_scope(
    body,
    doc = "Typed protocol control payload scope selected by the chunk header message type ID (1, 2, 3, 5, or 6)."
)]
pub enum ProtocolControlMessage {
    SetChunkSize(SetChunkSize),
    Abort(AbortMessage),
    Ack(Acknowledgement),
    WindowAckSize(WindowAckSize),
    SetPeerBandwidth(SetPeerBandwidth),
}

impl ProtocolControlMessage {
    pub(crate) fn message_type(&self) -> ProtocolControlMessageType {
        match self {
            Self::SetChunkSize(_) => ProtocolControlMessageType::SetChunkSize,
            Self::Abort(_) => ProtocolControlMessageType::Abort,
            Self::Ack(_) => ProtocolControlMessageType::Acknowledgement,
            Self::WindowAckSize(_) => ProtocolControlMessageType::WindowAckSize,
            Self::SetPeerBandwidth(_) => ProtocolControlMessageType::SetPeerBandwidth,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{SyntaxValue, ValueStatus, WireDecode, WireInspect};

    #[test]
    fn limit_type_is_an_assigned_control_code_even_for_dynamic() {
        for (byte, label) in [(0, "Hard"), (1, "Soft"), (2, "Dynamic")] {
            let raw = [0, 0, 16, 0, byte];
            let report = SetPeerBandwidth::inspect_slice(&raw);
            let packet = report.parsed.unwrap();
            assert_eq!(packet, SetPeerBandwidth::decode_exact(&raw[..]).unwrap());
            assert_eq!(packet.size, 4096);
            let node = report.tree.find_by_path("limit_type").unwrap();
            assert_eq!(node.span.byte_range(), 4..5);
            assert_eq!(node.value_info(), packet.limit_type.value_info());
            let info = node.value_info().unwrap();
            assert_eq!((info.label, info.status), (label, ValueStatus::Assigned));
        }
        let unknown = SetPeerBandwidth::inspect_slice(&[0, 0, 16, 0, 3]);
        assert!(matches!(
            unknown.parsed,
            Err(ChunkMessageError::InvalidBandwidthLimit(3))
        ));
        let node = unknown.tree.find_by_path("limit_type").unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(3));
        assert!(node.value_info().is_none());
    }
}
