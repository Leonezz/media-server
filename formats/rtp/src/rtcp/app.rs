use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspectWith,
    WireSchema,
};

use crate::{
    errors::RtpError,
    util::padding::{rtp_need_padding, rtp_write_padding},
};

use super::{RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType};

// @see: RFC 3550 6.7 APP: Application-Defined RTCP Packet
/// ```text
///  0                   1                   2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |V=2|P| subtype |  PT=APP=204   |              length           |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                           SSRC/CSRC                           |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                          name (ASCII)                         |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                   application-dependent data                ...
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtcp_app_packet", spec = media_standards::RFC3550, syntax = "6.7")]
pub struct RtcpAppPacket {
    #[wire(skip)]
    pub header: RtcpCommonHeader,
    /// SSRC or CSRC of the source associated with this application-defined packet.
    #[wire(domain = Identifier, hex)]
    pub ssrc: u32,
    /// Four-character ASCII identifier naming the set of application-defined RTCP packets.
    #[wire(domain = Identifier, fourcc)]
    pub name: [u8; 4],
    /// Application-dependent data bytes following the 4-byte ASCII name.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl RtcpPacketSizeTrait for RtcpAppPacket {
    fn raw_encoded_len(&self) -> usize {
        RtcpCommonHeader::LEN + 4 + 4 + self.payload.len()
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let raw_size = self.raw_encoded_len();
        RtcpCommonHeader {
            version: 2,
            padding: rtp_need_padding(raw_size),
            count: self.header.count,
            payload_type: RtcpPayloadType::App,
            length: (self.encoded_len() / 4 - 1) as u16,
        }
    }
}

impl WireInspectWith<RtcpCommonHeader> for RtcpAppPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        if header.payload_type != RtcpPayloadType::App {
            return Err(RtpError::WrongPayloadType(format!(
                "expect app payload type got {:?} instead",
                header.payload_type
            )));
        }
        let f = &Self::F;
        let ssrc = cursor.u32_be(f.ssrc)?;
        let name = cursor.array::<4>(f.name)?;
        let payload = cursor.remaining_bytes(f.payload);
        Ok(Self {
            header,
            ssrc,
            name,
            payload,
        })
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpAppPacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for RtcpAppPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let raw_size = self.raw_encoded_len();
        RtcpCommonHeader::checked_length(raw_size)?;
        self.get_header().encode(writer)?;
        writer.write_u32_be(self.ssrc);
        writer.write_slice(&self.name);
        writer.write_slice(&self.payload);
        rtp_write_padding(writer, raw_size);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
