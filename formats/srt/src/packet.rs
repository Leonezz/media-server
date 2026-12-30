//! Top-level SRT packet (`Data` or `Control`) with unified `WireDecode`/`WireInspect`/`WireEncode`.

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    control::SrtControlCif,
    errors::{SrtFormatError, SrtFormatResult},
    header::{ControlPacketHeader, ControlType, DataPacketHeader},
};

/// SRT data packet consisting of a 16-byte header and payload bytes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_data_packet", spec = media_standards::SRT_DRAFT_01)]
pub struct SrtDataPacket {
    /// Fixed 16-byte SRT data packet header.
    #[wire(domain = Structure)]
    pub header: DataPacketHeader,
    /// Data payload bytes carried by the packet.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl SrtDataPacket {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let header = cursor.scope(Self::F.header, DataPacketHeader::decode_wire)?;
        let len = cursor.remaining();
        let payload = cursor.bytes(Self::F.payload, len)?;
        Ok(Self { header, payload })
    }
}

impl WireEncode for SrtDataPacket {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        writer.transaction(|w| {
            self.header.encode(w)?;
            w.write_slice(&self.payload);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        16 + self.payload.len()
    }
}

/// SRT control packet consisting of a 16-byte header and Control Information Field.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_control_packet", spec = media_standards::SRT_DRAFT_01)]
pub struct SrtControlPacket {
    /// Fixed 16-byte SRT control packet header.
    #[wire(domain = Structure)]
    pub header: ControlPacketHeader,
    /// Control Information Field determined by the header type and subtype.
    #[wire(domain = Structure)]
    pub cif: SrtControlCif,
}

impl SrtControlPacket {
    /// The PEERERROR code is the second header word, even when a padding word follows.
    pub fn peer_error_code(&self) -> Option<u32> {
        (self.header.control_type == ControlType::PeerError
            && matches!(self.cif, SrtControlCif::PeerError(_)))
        .then_some(self.header.type_specific_info)
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let header = cursor.scope(Self::F.header, ControlPacketHeader::decode_wire)?;
        let cif = cursor.scope(Self::F.cif, |c| {
            SrtControlCif::decode_for(header.control_type, header.subtype, c)
        })?;
        Ok(Self { header, cif })
    }
}

impl WireEncode for SrtControlPacket {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        if (self.header.control_type.to_wire() == ControlType::PeerError.to_wire()
            || matches!(self.cif, SrtControlCif::PeerError(_)))
            && self.peer_error_code().is_none()
        {
            return Err(SrtFormatError::InvalidControl(
                "PEERERROR header and CIF disagree",
            ));
        }
        writer.transaction(|w| {
            self.header.encode(w)?;
            self.cif.encode(w)?;
            Ok(())
        })
    }
}

/// Top-level SRT wire packet discriminated by the leading control flag bit.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "srt_packet", variant_scopes, spec = media_standards::SRT_DRAFT_01)]
pub enum SrtPacket {
    /// Data packet carrying media or application payload bytes.
    Data(SrtDataPacket),
    /// Control packet carrying signaling, reliability, or key-management fields.
    Control(SrtControlPacket),
}

impl SrtPacket {
    pub fn dst_socket_id(&self) -> u32 {
        match self {
            Self::Data(p) => p.header.dst_socket_id,
            Self::Control(p) => p.header.dst_socket_id,
        }
    }

    pub fn timestamp_us(&self) -> u32 {
        match self {
            Self::Data(p) => p.header.timestamp_us,
            Self::Control(p) => p.header.timestamp_us,
        }
    }

    pub fn is_control(&self) -> bool {
        matches!(self, Self::Control(_))
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        let mut first = [0u8; 1];
        if cursor.peek_up_to(&mut first) == 0 {
            return Err(SrtFormatError::Truncated {
                needed: 16,
                available: 0,
            });
        }
        if (first[0] & 0x80) != 0 {
            Ok(Self::Control(
                cursor.scope(Self::F.control, SrtControlPacket::decode_wire)?,
            ))
        } else {
            Ok(Self::Data(
                cursor.scope(Self::F.data, SrtDataPacket::decode_wire)?,
            ))
        }
    }
}

impl WireInspect for SrtPacket {
    type Error = SrtFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SrtFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for SrtPacket {
    type Error = SrtFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SrtPacket {
    type Error = SrtFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SrtFormatResult<()> {
        match self {
            Self::Data(p) => p.encode(writer),
            Self::Control(p) => p.encode(writer),
        }
    }
}
