use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::errors::RtpError;

use super::payload_types::RtcpPayloadType;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtcpCommonHeader {
    pub version: u8,
    pub padding: bool,
    pub count: u8,
    pub payload_type: RtcpPayloadType,
    /// The length of this RTCP packet in 32-bit words minus one,
    /// including the header and any padding.
    /// (The offset of one makes zero a valid length and avoids
    /// a possible infinite loop in scanning a compound RTCP packet,
    /// while counting 32-bit words avoids a validity check for a multiple of 4.)
    pub length: u16,
}

impl RtcpCommonHeader {
    pub const LEN: usize = 4;
}

impl WireDecode for RtcpCommonHeader {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let word = reader.read_u32_be()?;
        Ok(Self {
            version: ((word >> 30) & 0b11) as u8,
            padding: ((word >> 29) & 0b1) == 0b1,
            count: ((word >> 24) & 0b1_1111) as u8,
            payload_type: (((word >> 16) & 0b1111_1111) as u8).try_into()?,
            length: (word & 0xFFFF) as u16,
        })
    }
}

impl WireEncode for RtcpCommonHeader {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let word = ((self.version as u32) << 30)
            | ((self.padding as u32) << 29)
            | ((self.count as u32) << 24)
            | ((u8::from(self.payload_type) as u32) << 16)
            | (self.length as u32);
        writer.write_u32_be(word);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}
