use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    util::padding::rtp_get_padding_size,
};

use super::payload_types::RtcpPayloadType;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtcp_common_header")]
#[wire_scope(flags)]
pub struct RtcpCommonHeader {
    pub version: u8,
    pub padding: bool,
    #[wire(rename = "RC")]
    pub count: u8,
    pub payload_type: RtcpPayloadType,
    /// The length of this RTCP packet in 32-bit words minus one,
    #[wire(unit = "words - 1")]
    pub length: u16,
}

impl RtcpCommonHeader {
    pub const LEN: usize = 4;

    pub(super) fn checked_length(raw: usize) -> RtpResult<u16> {
        raw.checked_add(rtp_get_padding_size(raw))
            .and_then(|len| (len / 4).checked_sub(1))
            .and_then(|words| u16::try_from(words).ok())
            .ok_or(RtpError::RtcpPacketTooLong)
    }

    pub(super) fn report(
        payload_type: RtcpPayloadType,
        count: usize,
        raw: usize,
    ) -> RtpResult<Self> {
        if count > 31 {
            return Err(RtpError::TooManyReportBlocks);
        }
        Ok(Self {
            version: 2,
            padding: !raw.is_multiple_of(4),
            count: u8::try_from(count).map_err(|_| RtpError::TooManyReportBlocks)?,
            payload_type,
            length: Self::checked_length(raw)?,
        })
    }

    pub(super) fn validate(&self) -> RtpResult<()> {
        if self.version != 2 {
            return Err(RtpError::InvalidVersion(self.version));
        }
        if self.count > 31 {
            return Err(RtpError::InvalidRtcpCount(usize::from(self.count)));
        }
        Ok(())
    }
}

impl WireInspect for RtcpCommonHeader {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (version, padding, count) = c.msb_fields::<1, _, _, RtpError, _>(f.flags, |b| {
            Ok((
                b.u8_bits(f.version, 2)?,
                b.bit(f.padding)?,
                b.u8_bits(f.count, 5)?,
            ))
        })?;
        let payload_type = c.try_map_u8(f.payload_type, RtcpPayloadType::try_from)?;
        let length = c.u16_be(f.length)?;
        let header = Self {
            version,
            padding,
            count,
            payload_type,
            length,
        };
        header.validate()?;
        Ok(header)
    }
}

impl WireDecode for RtcpCommonHeader {
    type Error = RtpError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtcpCommonHeader {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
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
