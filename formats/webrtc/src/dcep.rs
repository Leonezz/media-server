//! Pure Sans-I/O RFC 8832 Data Channel Establishment Protocol (DCEP) syntax and `WireInspect`.

use thiserror::Error;
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireCodecError, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

pub const PPID_DCEP: u32 = 50;
pub const PPID_WEBRTC_STRING: u32 = 51;
pub const PPID_WEBRTC_BINARY: u32 = 53;
pub const PPID_WEBRTC_STRING_EMPTY: u32 = 56;
pub const PPID_WEBRTC_BINARY_EMPTY: u32 = 57;

pub const DCEP_MSG_ACK: u8 = 0x02;
pub const DCEP_MSG_OPEN: u8 = 0x03;

pub const MAX_DCEP_LABEL_BYTES: usize = 1024;
pub const MAX_DCEP_PROTOCOL_BYTES: usize = 1024;

pub type DcepResult<T> = Result<T, DcepError>;

#[derive(Debug, Error)]
pub enum DcepError {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("unknown DCEP message type: 0x{0:02x}")]
    UnknownMessageType(u8),
    #[error("unknown DCEP channel type: 0x{0:02x}")]
    UnknownChannelType(u8),
    #[error("DCEP field {field} length {actual} exceeds limit {limit}")]
    FieldTooLong {
        field: &'static str,
        actual: usize,
        limit: usize,
    },
    #[error("invalid UTF-8 in DCEP field {0}")]
    InvalidUtf8(&'static str),
    #[error("unexpected trailing bytes in DCEP ACK")]
    UnexpectedAckPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum DcepChannelType {
    Reliable = 0x00,
    ReliableUnordered = 0x80,
    PartialReliableRexmit = 0x01,
    PartialReliableRexmitUnordered = 0x81,
    PartialReliableTimed = 0x02,
    PartialReliableTimedUnordered = 0x82,
}

impl DcepChannelType {
    pub const fn from_u8(raw: u8) -> DcepResult<Self> {
        match raw {
            0x00 => Ok(Self::Reliable),
            0x80 => Ok(Self::ReliableUnordered),
            0x01 => Ok(Self::PartialReliableRexmit),
            0x81 => Ok(Self::PartialReliableRexmitUnordered),
            0x02 => Ok(Self::PartialReliableTimed),
            0x82 => Ok(Self::PartialReliableTimedUnordered),
            other => Err(DcepError::UnknownChannelType(other)),
        }
    }

    pub const fn is_unordered(self) -> bool {
        (self as u8) & 0x80 != 0
    }
}

/// Payload of a DATA_CHANNEL_OPEN control message.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dcep_open", spec = media_standards::RFC8832, syntax = "5.1")]
#[wire_transient(label_len, doc = "Length in bytes of the UTF-8 channel label field.")]
#[wire_transient(protocol_len, doc = "Length in bytes of the UTF-8 subprotocol field.")]
pub struct DataChannelOpen {
    /// Channel reliability and ordering mode identifier.
    pub channel_type: DcepChannelType,
    /// Channel scheduling priority value.
    pub priority: u16,
    /// Maximum retransmissions or lifetime in milliseconds depending on channel type.
    pub reliability_parameter: u32,
    /// UTF-8 label identifying the data channel.
    pub label: String,
    /// UTF-8 subprotocol name for the data channel.
    pub protocol: String,
}

/// WebRTC Data Channel Establishment Protocol control message.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dcep_message", variant_scopes, spec = media_standards::RFC8832, syntax = "5")]
#[wire_transient(
    msg_type,
    doc = "Message type identifier selecting OPEN (0x03) or ACK (0x02)."
)]
pub enum DcepMessage {
    /// Request to open a new data channel with negotiated parameters.
    #[wire(reference(spec = media_standards::RFC8832, role = syntax, clause = "5.1"))]
    Open(DataChannelOpen),
    /// Acknowledgement confirming receipt of a DATA_CHANNEL_OPEN message.
    #[wire(reference(spec = media_standards::RFC8832, role = syntax, clause = "5.2"))]
    Ack,
}

impl DcepMessage {
    pub fn encode_to_bytes(&self) -> DcepResult<Bytes> {
        let mut buf = BytesMut::new();
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> DcepResult<Self> {
        let msg_type = cursor.try_map_u8(Self::F.msg_type, |t| match t {
            DCEP_MSG_ACK | DCEP_MSG_OPEN => Ok(t),
            other => Err(DcepError::UnknownMessageType(other)),
        })?;
        match msg_type {
            DCEP_MSG_ACK => {
                if cursor.remaining() != 0 {
                    return Err(DcepError::UnexpectedAckPayload);
                }
                Ok(Self::Ack)
            }
            DCEP_MSG_OPEN => {
                let open = cursor.scope(Self::F.open, |c| {
                    let f = DataChannelOpen::F;
                    let channel_type = c.try_map_u8(f.channel_type, DcepChannelType::from_u8)?;
                    let priority = c.u16_be(f.priority)?;
                    let reliability_parameter = c.u32_be(f.reliability_parameter)?;
                    let label_len = c.try_map_u16_be(f.label_len, |n| {
                        let len = usize::from(n);
                        if len > MAX_DCEP_LABEL_BYTES {
                            Err(DcepError::FieldTooLong {
                                field: "label",
                                actual: len,
                                limit: MAX_DCEP_LABEL_BYTES,
                            })
                        } else {
                            Ok(len)
                        }
                    })?;
                    let protocol_len = c.try_map_u16_be(f.protocol_len, |n| {
                        let len = usize::from(n);
                        if len > MAX_DCEP_PROTOCOL_BYTES {
                            Err(DcepError::FieldTooLong {
                                field: "protocol",
                                actual: len,
                                limit: MAX_DCEP_PROTOCOL_BYTES,
                            })
                        } else {
                            Ok(len)
                        }
                    })?;
                    let label = c.try_map_bytes(f.label, label_len, |b| {
                        std::str::from_utf8(&b)
                            .map(str::to_owned)
                            .map_err(|_| DcepError::InvalidUtf8("label"))
                    })?;
                    let protocol = c.try_map_bytes(f.protocol, protocol_len, |b| {
                        std::str::from_utf8(&b)
                            .map(str::to_owned)
                            .map_err(|_| DcepError::InvalidUtf8("protocol"))
                    })?;
                    Ok::<_, DcepError>(DataChannelOpen {
                        channel_type,
                        priority,
                        reliability_parameter,
                        label,
                        protocol,
                    })
                })?;
                Ok(Self::Open(open))
            }
            _ => unreachable!(),
        }
    }
}

impl WireInspect for DcepMessage {
    type Error = DcepError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> DcepResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for DcepMessage {
    type Error = DcepError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> DcepResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DcepMessage {
    type Error = DcepError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> DcepResult<()> {
        match self {
            Self::Ack => writer.write_u8(DCEP_MSG_ACK),
            Self::Open(o) => {
                if o.label.len() > MAX_DCEP_LABEL_BYTES {
                    return Err(DcepError::FieldTooLong {
                        field: "label",
                        actual: o.label.len(),
                        limit: MAX_DCEP_LABEL_BYTES,
                    });
                }
                if o.protocol.len() > MAX_DCEP_PROTOCOL_BYTES {
                    return Err(DcepError::FieldTooLong {
                        field: "protocol",
                        actual: o.protocol.len(),
                        limit: MAX_DCEP_PROTOCOL_BYTES,
                    });
                }
                writer.write_u8(DCEP_MSG_OPEN);
                writer.write_u8(o.channel_type as u8);
                writer.write_u16_be(o.priority);
                writer.write_u32_be(o.reliability_parameter);
                writer.write_u16_be(o.label.len() as u16);
                writer.write_u16_be(o.protocol.len() as u16);
                writer.write_slice(o.label.as_bytes());
                writer.write_slice(o.protocol.as_bytes());
            }
        }
        Ok(())
    }
}
