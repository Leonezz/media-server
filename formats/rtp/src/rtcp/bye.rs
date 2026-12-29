use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspectWith,
    WireSchema,
};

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
#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtcp_bye_packet", spec = media_standards::RFC3550, syntax = "6.6")]
#[wire_transient(
    reason_length,
    domain = Numeric,
    doc = "Optional 1-byte UTF-8 byte length of the leaving reason when bytes remain after the SSRC list."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Trailing zero alignment bytes padding the optional reason text to a 32-bit boundary."
)]
pub struct RtcpByePacket {
    /// Indexed SSRC or CSRC identifiers of sources leaving the session (count set by common header SC, 0..=31).
    #[wire(domain = Identifier, rename = "ssrc", hex)]
    pub ssrc_list: Vec<u32>,
    /// Optional UTF-8 text explaining why the listed sources are leaving (up to 255 bytes).
    #[wire(domain = Text)]
    pub leave_reason: Option<String>,
}

impl RtcpByePacket {
    pub(super) fn validate(&self) -> RtpResult<()> {
        if self.ssrc_list.len() > 31 {
            return Err(RtpError::InvalidRtcpCount(self.ssrc_list.len()));
        }
        if let Some(reason) = &self.leave_reason
            && reason.len() > usize::from(u8::MAX)
        {
            return Err(RtpError::ByeReasonTooLarge(reason.len()));
        }
        Ok(())
    }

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

impl WireInspectWith<RtcpCommonHeader> for RtcpByePacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        if header.payload_type != RtcpPayloadType::Bye {
            return Err(RtpError::WrongPayloadType(format!(
                "expect bye payload type got {:?} instead",
                header.payload_type
            )));
        }
        let f = &Self::F;
        let mut ssrc_list = Vec::with_capacity(header.count as usize);
        for i in 0..header.count as usize {
            ssrc_list.push(cursor.u32_be_indexed(f.ssrc_list, i as u32)?);
        }

        let leave_reason = if cursor.has_remaining() {
            let length = cursor.u8(f.reason_length)? as usize;
            let reason = if length > 0 {
                let bytes = cursor.bytes(f.leave_reason, length)?;
                Some(std::str::from_utf8(&bytes)?.to_owned())
            } else {
                None
            };
            if cursor.has_remaining() {
                let _ = cursor.remaining_bytes(f.padding);
            }
            reason
        } else {
            None
        };

        Ok(Self {
            ssrc_list,
            leave_reason,
        })
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpByePacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for RtcpByePacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        let raw_size = self.raw_encoded_len();
        self.get_header().encode(writer)?;
        for &ssrc in &self.ssrc_list {
            writer.write_u32_be(ssrc);
        }
        if let Some(buffer) = &self.leave_reason {
            writer.write_u8(u8::try_from(buffer.len()).expect("checked BYE reason length"));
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

    pub fn build(self) -> RtpResult<RtcpByePacket> {
        self.0.validate()?;
        Ok(self.0)
    }
}

#[test]
fn bye_error_keeps_only_the_byte_count() {
    let error = RtcpByePacket::builder()
        .ssrc(7)
        .reason("PRIVATE".repeat(40))
        .build()
        .unwrap_err();
    assert!(matches!(error, RtpError::ByeReasonTooLarge(280)));
    assert!(!format!("{error:?} {error}").contains("PRIVATE"));
}
