use num::ToPrimitive;
use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecodeWith, WireEncode};

use crate::{
    errors::{RtpError, RtpResult},
    util::padding::{rtp_need_padding, rtp_write_padding},
};

use super::{RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType};

// @see: RFC 3550 6.6 BYE: Goodbye RTCP Packet
/// ```text
///        0                   1                   2                   3
///        0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
///       +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///       |V=2|P|    SC   |   PT=BYE=203  |            length             |
///       +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///       |                             SSRC/CSRC                         |
///       +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///       :                               ...                             :
///       +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// (opt) |     length    |             reason for leaving              ...
///       +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, Default, Clone)]
pub struct RtcpByePacket {
    pub header: RtcpCommonHeader,
    pub ssrc_list: Vec<u32>,
    pub leave_reason: Option<String>,
}

impl RtcpByePacket {
    pub fn builder() -> RtcpByePacketBuilder {
        RtcpByePacketBuilder::new()
    }
}

impl RtcpPacketSizeTrait for RtcpByePacket {
    fn raw_encoded_len(&self) -> usize {
        RtcpCommonHeader::LEN
            + self.ssrc_list.len() * 4
            + self.leave_reason.as_ref().map_or(0, |v| v.len() + 1)
    }

    fn get_header(&self) -> RtcpCommonHeader {
        let raw_size = self.raw_encoded_len();
        RtcpCommonHeader {
            version: 2,
            padding: rtp_need_padding(raw_size),
            count: self.ssrc_list.len() as u8,
            payload_type: RtcpPayloadType::Bye,
            length: (self.encoded_len() / 4 - 1) as u16,
        }
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpByePacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        if header.payload_type != RtcpPayloadType::Bye {
            return Err(RtpError::WrongPayloadType(format!(
                "expect bye payload type got {:?} instead",
                header.payload_type
            )));
        }
        let mut ssrc_list = Vec::with_capacity(header.count as usize);
        for _ in 0..header.count {
            ssrc_list.push(reader.read_u32_be()?);
        }

        let leave_reason = if reader.has_remaining() {
            let length = reader.read_u8()? as usize;
            let reason = if length > 0 {
                Some(reader.read_utf8(length)?)
            } else {
                None
            };
            if reader.has_remaining() {
                reader.advance(reader.remaining())?;
            }
            reason
        } else {
            None
        };

        Ok(Self {
            header,
            ssrc_list,
            leave_reason,
        })
    }
}

impl WireEncode for RtcpByePacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let raw_size = self.raw_encoded_len();
        self.get_header().encode(writer)?;
        for &ssrc in &self.ssrc_list {
            writer.write_u32_be(ssrc);
        }
        if let Some(buffer) = &self.leave_reason {
            writer.write_u8(buffer.len().to_u8().unwrap());
            writer.write_slice(buffer.as_bytes());
        }
        rtp_write_padding(writer, raw_size);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[derive(Debug, Default)]
pub struct RtcpByePacketBuilder(RtcpByePacket);

impl RtcpByePacketBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn ssrc(mut self, ssrc: u32) -> Self {
        self.0.ssrc_list.push(ssrc);
        self
    }

    pub fn ssrcs(mut self, mut ssrcs: Vec<u32>) -> Self {
        self.0.ssrc_list.append(&mut ssrcs);
        self
    }

    pub fn reason(mut self, reason: String) -> Self {
        self.0.leave_reason = Some(reason);
        self
    }

    pub fn build(mut self) -> RtpResult<RtcpByePacket> {
        if self.0.ssrc_list.len() > 31 {
            return Err(RtpError::TooManyCSRC);
        }
        if let Some(reason) = &self.0.leave_reason
            && reason.len() > 255
        {
            return Err(RtpError::ByeReasonTooLarge(reason.clone()));
        }
        self.0.header = self.0.get_header();
        Ok(self.0)
    }
}
