//! SRT 16-byte Data and Control packet headers with bit-level `WireInspect`.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{SrtFormatError, SrtFormatResult},
    seq::{MsgNumber, SeqNumber},
};

pub const SRT_HEADER_LEN: usize = 16;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "srt.packet_position", spec = media_standards::SRT_DRAFT_01, clause = "3.1")]
#[repr(u8)]
pub enum PacketPosition {
    /// A fragment between the first and last packets of a message.
    Middle = 0b00,
    /// The final packet of a fragmented message.
    Last = 0b01,
    /// The first packet of a fragmented message.
    First = 0b10,
    /// A complete message contained in a single packet.
    #[default]
    Solo = 0b11,
}

impl PacketPosition {
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0b00 => Self::Middle,
            0b01 => Self::Last,
            0b10 => Self::First,
            _ => Self::Solo,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum KeySpec {
    #[default]
    Unencrypted = 0b00,
    Even = 0b01,
    Odd = 0b10,
    InvalidOrBoth = 0b11,
}

impl KeySpec {
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0b00 => Self::Unencrypted,
            0b01 => Self::Even,
            0b10 => Self::Odd,
            _ => Self::InvalidOrBoth,
        }
    }
}

// KK describes the data packet's encryption here. In a KM message the same
// bits describe which keys are supplied, including a valid two-key case.
wire_codec::value_table! {
    DataKeySpec, "srt.data_key_spec", media_standards::SRT_DRAFT_01, "3.1",
    [
        (Exact(KeySpec::Unencrypted as u64), Assigned, "Unencrypted", "The data payload is in the clear."),
        (Exact(KeySpec::Even as u64), Assigned, "Even", "The even stream key protects the data payload."),
        (Exact(KeySpec::Odd as u64), Assigned, "Odd", "The odd stream key protects the data payload."),
        (Exact(KeySpec::InvalidOrBoth as u64), Forbidden, "ControlOnly", "Only control packets may select both keys."),
    ]
}

const CONTROL_TYPE_MASK: u16 = 0x7fff;

macro_rules! control_types {
    ($($(#[$attr:meta])* $variant:ident = $code:tt,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = "srt.control_type", spec = media_standards::SRT_DRAFT_01, clause = "Table 1")]
        pub enum ControlType {
            $(
                $(#[$attr])*
                #[inspect(value = $code)]
                $variant,
            )+
            #[inspect(none)]
            Unknown(u16),
        }

        impl ControlType {
            #[inline]
            pub const fn from_wire(raw: u16) -> Self {
                match raw & CONTROL_TYPE_MASK {
                    $($code => Self::$variant,)+
                    other => Self::Unknown(other),
                }
            }

            #[inline]
            pub const fn to_wire(self) -> u16 {
                match self {
                    $(Self::$variant => $code,)+
                    Self::Unknown(v) => v & CONTROL_TYPE_MASK,
                }
            }
        }
    };
}

control_types! {
    /// Exchanges connection parameters with the peer.
    #[inspect(label = "HANDSHAKE")]
    Handshake = 0x0000,
    /// Signals that an idle peer is still present.
    #[inspect(label = "KEEPALIVE")]
    KeepAlive = 0x0001,
    /// Acknowledges received data packets.
    #[inspect(label = "ACK")]
    Ack = 0x0002,
    /// Reports missing packet sequence numbers.
    #[inspect(label = "NAK")]
    Nak = 0x0003,
    /// Reserved for future notification of receiver-side congestion.
    #[inspect(label = "Congestion Warning", status = reserved, spec = media_standards::SRT_DRAFT_01, clause = "3.2.6")]
    CongestionWarning = 0x0004,
    /// Requests termination of the connection.
    #[inspect(label = "SHUTDOWN")]
    Shutdown = 0x0005,
    /// Confirms reception of an acknowledgement.
    #[inspect(label = "ACKACK")]
    AckAck = 0x0006,
    /// Requests removal of the specified message.
    #[inspect(label = "DROPREQ")]
    DropReq = 0x0007,
    /// Reports a processing error at the receiver in the type-specific header word.
    #[inspect(label = "PEERERROR", spec = media_standards::SRT_DRAFT_01, clause = "3.2.10")]
    PeerError = 0x0008,
    /// Identifies a user-defined control message.
    #[inspect(label = "User-Defined Type", status = private)]
    UserDefined = 0x7fff,
}

/// 16-byte SRT data packet header.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_data_header", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(
    flags_and_seq,
    doc = "First eight bytes containing packet type flag, sequence number, message flags, and message number."
)]
#[wire_transient(is_control, domain = Fixed, doc = "Packet type flag (0 for data packets).")]
pub struct DataPacketHeader {
    /// 31-bit packet sequence number.
    #[wire(domain = Numeric)]
    pub seq_number: SeqNumber,
    /// Two-bit packet position flag indicating solo, first, middle, or last packet of a message.
    #[wire(values = PacketPosition)]
    pub position: PacketPosition,
    /// Indicates whether the message must be delivered in order.
    #[wire(domain = Flag)]
    pub in_order: bool,
    /// Data encryption selector. A data packet cannot select both keys.
    #[wire(values = DataKeySpec)]
    pub encryption: KeySpec,
    /// Indicates whether this packet is a retransmission.
    #[wire(domain = Flag)]
    pub retransmitted: bool,
    /// 26-bit message sequence number grouping related packets.
    #[wire(domain = Numeric)]
    pub msg_number: MsgNumber,
    /// Packet timestamp in microseconds relative to connection start.
    #[wire(domain = Numeric)]
    pub timestamp_us: u32,
    /// Destination SRT socket identifier.
    #[wire(domain = Identifier)]
    pub dst_socket_id: u32,
}

impl DataPacketHeader {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let (seq_number, position, in_order, encryption, retransmitted, msg_number) = cursor
            .msb_fields::<8, _, _, _, _>(Self::F.flags_and_seq, |bc| {
                let _is_control = bc.try_map_bits(Self::F.is_control, 1, |raw| {
                    if raw != 0 {
                        Err(SrtFormatError::InvalidControl(
                            "expected data packet flag F=0",
                        ))
                    } else {
                        Ok(false)
                    }
                })?;
                let seq_raw = bc.u32_bits(Self::F.seq_number, 31)?;
                let pos = PacketPosition::from_bits(bc.u8_bits(Self::F.position, 2)?);
                let in_order = bc.bit(Self::F.in_order)?;
                let enc = KeySpec::from_bits(bc.u8_bits(Self::F.encryption, 2)?);
                let rexmit = bc.bit(Self::F.retransmitted)?;
                let msg_raw = bc.u32_bits(Self::F.msg_number, 26)?;
                Ok::<_, SrtFormatError>((
                    SeqNumber::from_masked(seq_raw),
                    pos,
                    in_order,
                    enc,
                    rexmit,
                    MsgNumber::from_masked(msg_raw),
                ))
            })?;
        let timestamp_us = cursor.u32_be(Self::F.timestamp_us)?;
        let dst_socket_id = cursor.u32_be(Self::F.dst_socket_id)?;
        Ok(Self {
            seq_number,
            position,
            in_order,
            encryption,
            retransmitted,
            msg_number,
            timestamp_us,
            dst_socket_id,
        })
    }

    pub fn encode_to_array(&self) -> [u8; SRT_HEADER_LEN] {
        let mut out = [0u8; SRT_HEADER_LEN];
        out[0..4].copy_from_slice(&(self.seq_number.get() & 0x7FFF_FFFF).to_be_bytes());
        let word1 = ((self.position as u32) << 30)
            | (u32::from(self.in_order) << 29)
            | ((self.encryption as u32) << 27)
            | (u32::from(self.retransmitted) << 26)
            | (self.msg_number.get() & 0x03FF_FFFF);
        out[4..8].copy_from_slice(&word1.to_be_bytes());
        out[8..12].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[12..16].copy_from_slice(&self.dst_socket_id.to_be_bytes());
        out
    }

    pub fn with_encryption_and_rexmit(mut self, encryption: KeySpec, retransmitted: bool) -> Self {
        self.encryption = encryption;
        self.retransmitted = retransmitted;
        self
    }
}

impl WireInspect for DataPacketHeader {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for DataPacketHeader {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DataPacketHeader {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        writer.write_slice(&self.encode_to_array());
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        SRT_HEADER_LEN
    }
}

/// 16-byte SRT control packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_control_header", spec = media_standards::SRT_DRAFT_01)]
#[wire_scope(
    flags_and_type,
    doc = "First four bytes containing packet type flag, control type, and subtype."
)]
#[wire_transient(is_control, domain = Fixed, doc = "Packet type flag (1 for control packets).")]
pub struct ControlPacketHeader {
    /// 15-bit control packet type identifier.
    #[wire(values = ControlType, syntax = "3.2")]
    pub control_type: ControlType,
    /// Subtype selected by control type, e.g. KMREQ (3) and KMRSP (4) under User-Defined Type.
    #[wire(domain = Contextual)]
    pub subtype: u16,
    /// Control-type-specific word, e.g. ACK number, DROPREQ message number or PEERERROR code.
    #[wire(syntax = "3.2", domain = Contextual)]
    pub type_specific_info: u32,
    /// Packet timestamp in microseconds relative to connection start.
    #[wire(domain = Numeric)]
    pub timestamp_us: u32,
    /// Destination SRT socket identifier.
    #[wire(domain = Identifier)]
    pub dst_socket_id: u32,
}

impl ControlPacketHeader {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let (control_type, subtype) =
            cursor.msb_fields::<4, _, _, _, _>(Self::F.flags_and_type, |bc| {
                let _is_control = bc.try_map_bits(Self::F.is_control, 1, |raw| {
                    if raw == 0 {
                        Err(SrtFormatError::InvalidControl(
                            "expected control packet flag F=1",
                        ))
                    } else {
                        Ok(true)
                    }
                })?;
                let ctype = ControlType::from_wire(bc.u16_bits(Self::F.control_type, 15)?);
                let subtype = bc.u16_bits(Self::F.subtype, 16)?;
                Ok::<_, SrtFormatError>((ctype, subtype))
            })?;
        let type_specific_info = cursor.u32_be(Self::F.type_specific_info)?;
        let timestamp_us = cursor.u32_be(Self::F.timestamp_us)?;
        let dst_socket_id = cursor.u32_be(Self::F.dst_socket_id)?;
        Ok(Self {
            control_type,
            subtype,
            type_specific_info,
            timestamp_us,
            dst_socket_id,
        })
    }

    pub fn encode_to_array(&self) -> [u8; SRT_HEADER_LEN] {
        let mut out = [0u8; SRT_HEADER_LEN];
        let word0 = 0x8000_0000u32
            | (u32::from(self.control_type.to_wire()) << 16)
            | u32::from(self.subtype);
        out[0..4].copy_from_slice(&word0.to_be_bytes());
        out[4..8].copy_from_slice(&self.type_specific_info.to_be_bytes());
        out[8..12].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[12..16].copy_from_slice(&self.dst_socket_id.to_be_bytes());
        out
    }
}

impl WireInspect for ControlPacketHeader {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for ControlPacketHeader {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ControlPacketHeader {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        writer.write_slice(&self.encode_to_array());
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        SRT_HEADER_LEN
    }
}
