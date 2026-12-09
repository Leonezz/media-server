use tokio_util::bytes::{Buf, Bytes};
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
#[derive(Debug, Clone)]
pub struct RtcpAppPacket {
    pub header: RtcpCommonHeader,
    pub ssrc: u32,
    pub name: [u8; 4],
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
            count: self.header.count & 0x1F,
            payload_type: RtcpPayloadType::App,
            length: (self.encoded_len() / 4 - 1) as u16,
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "rtcp_app_packet")]
#[wire_transient(ssrc, hex)]
#[wire_transient(name, fourcc)]
#[wire_transient(payload)]
struct RtcpAppPacketSchema;

impl WireInspectWith<RtcpCommonHeader> for RtcpAppPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtcpAppPacketSchema::SCHEMA;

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
        let f = &RtcpAppPacketSchema::F;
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
