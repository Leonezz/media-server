use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireDecodeWith, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    util::padding::rtp_write_padding,
};

use super::{
    RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType,
    report_block::ReportBlock, simple_ntp::SimpleNtp,
};

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtcp_sender_info", spec = media_standards::RFC3550, syntax = "6.4.1")]
pub struct SenderInfo {
    /// NTP time corresponding to the RTP timestamp in this report.
    #[wire(domain = Numeric, hex)]
    pub ntp_timestamp: SimpleNtp,
    /// Sampling clock value for the same instant as the NTP timestamp.
    #[wire(domain = Numeric, unit = "RTP clock ticks")]
    pub rtp_timestamp: u32,
    /// RTP data packets sent by this source since transmission began.
    #[wire(domain = Numeric, unit = "packets")]
    pub sender_packet_count: u32,
    /// RTP payload bytes sent by this source, excluding headers and padding.
    #[wire(domain = Numeric, unit = "bytes")]
    pub sender_octet_count: u32,
}

impl SenderInfo {
    pub const LEN: usize = 20;
}

impl WireInspect for SenderInfo {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let ntp_timestamp = cursor.u64_be(f.ntp_timestamp)?;
        let rtp_timestamp = cursor.u32_be(f.rtp_timestamp)?;
        let sender_packet_count = cursor.u32_be(f.sender_packet_count)?;
        let sender_octet_count = cursor.u32_be(f.sender_octet_count)?;
        Ok(Self {
            ntp_timestamp: ntp_timestamp.into(),
            rtp_timestamp,
            sender_packet_count,
            sender_octet_count,
        })
    }
}

impl WireDecode for SenderInfo {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SenderInfo {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u64_be(self.ntp_timestamp.into());
        writer.write_u32_be(self.rtp_timestamp);
        writer.write_u32_be(self.sender_packet_count);
        writer.write_u32_be(self.sender_octet_count);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

// @see: RFC 3550 6.4.1 SR: Sender Report RTCP Packet
/// ```text
///         0                   1                   2                   3
///         0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// header |V=2|P|   RC    |   PT=SR=200   |             length            |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                           SSRC of sender                      |
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// sender |             NTP timestamp, most significant word              |
/// info   +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |             NTP timestamp, least significant word             |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                         RTP timestamp                         |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                      sender’s packet count                    |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                      sender’s octet count                     |
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// report |                 SSRC_1 (SSRC of first source)                 |
/// block  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///     1  | fraction lost |        cumulative number of packets lost      |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |          extended highest sequence number received            |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                      interarrival jitter                      |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                        last SR (LSR)                          |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///        |                 delay since last SR (DLSR)                    |
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
/// report |              SSRC_2 (SSRC of second source)                   |
/// block  +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///     2  :                            ...                                :
///        +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
///        |                profile-specific extensions                    |
///        +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtcp_sender_report", spec = media_standards::RFC3550, syntax = "6.4.1")]
pub struct RtcpSenderReport {
    /// SSRC of the active sender originating this sender report.
    #[wire(domain = Identifier, hex)]
    pub sender_ssrc: u32,
    /// 20-byte sender timing and transmission counters correlating NTP wallclock time with the RTP clock.
    #[wire(domain = Structure)]
    pub sender_info: SenderInfo,
    /// Indexed per-source reception statistics blocks (0..=31, count given by common header RC).
    #[wire(domain = Structure, rename = "report_block")]
    report_blocks: Vec<ReportBlock>,
    /// Optional profile-specific extension bytes remaining after the reception report blocks.
    #[wire(domain = Opaque)]
    profile_specific_extension: Option<Bytes>,
}

impl RtcpSenderReport {
    fn checked_header(&self) -> RtpResult<RtcpCommonHeader> {
        RtcpCommonHeader::report(
            RtcpPayloadType::SenderReport,
            self.report_blocks.len(),
            self.raw_encoded_len(),
        )
    }

    pub fn report_blocks(&self) -> &[ReportBlock] {
        &self.report_blocks
    }

    pub fn profile_specific_extension(&self) -> Option<&[u8]> {
        self.profile_specific_extension.as_deref()
    }

    pub fn builder() -> RtcpSenderReportBuilder {
        RtcpSenderReportBuilder::new()
    }
}

impl RtcpPacketSizeTrait for RtcpSenderReport {
    fn raw_encoded_len(&self) -> usize {
        RtcpCommonHeader::LEN
            + 4
            + SenderInfo::LEN
            + self.report_blocks.len() * ReportBlock::LEN
            + self
                .profile_specific_extension
                .as_ref()
                .map_or(0, |v| v.len())
    }

    fn get_header(&self) -> RtcpCommonHeader {
        self.checked_header().expect("validated RTCP report")
    }
}

impl WireInspectWith<RtcpCommonHeader> for RtcpSenderReport {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        if header.payload_type != RtcpPayloadType::SenderReport {
            return Err(RtpError::WrongPayloadType(format!(
                "expect sender report payload type, got {:?} instead",
                header.payload_type
            )));
        }

        let f = &Self::F;
        let sender_ssrc = cursor.u32_be(f.sender_ssrc)?;
        let sender_info = cursor.scope(f.sender_info, SenderInfo::decode_wire)?;

        let mut report_blocks = Vec::with_capacity(header.count as usize);
        for i in 0..header.count as usize {
            report_blocks.push(cursor.scope_indexed(
                f.report_blocks,
                i as u32,
                ReportBlock::decode_wire,
            )?);
        }

        let profile_specific_extension = if cursor.has_remaining() {
            Some(cursor.remaining_bytes(f.profile_specific_extension))
        } else {
            None
        };

        let report = Self {
            sender_ssrc,
            sender_info,
            report_blocks,
            profile_specific_extension,
        };
        report.checked_header()?;
        Ok(report)
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpSenderReport {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for RtcpSenderReport {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let raw_size = self.raw_encoded_len();
        self.get_header().encode(writer)?;
        writer.write_u32_be(self.sender_ssrc);
        self.sender_info.encode(writer)?;
        for block in &self.report_blocks {
            block.encode(writer)?;
        }
        if let Some(buffer) = &self.profile_specific_extension {
            writer.write_slice(buffer);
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
pub struct RtcpSenderReportBuilder(RtcpSenderReport);

impl RtcpSenderReportBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn ssrc(mut self, ssrc: u32) -> Self {
        self.0.sender_ssrc = ssrc;
        self
    }

    pub fn ntp(mut self, ntp: SimpleNtp) -> Self {
        self.0.sender_info.ntp_timestamp = ntp;
        self
    }

    pub fn rtp_timestamp(mut self, rtp_timestamp: u32) -> Self {
        self.0.sender_info.rtp_timestamp = rtp_timestamp;
        self
    }

    pub fn sender_packet_count(mut self, packet_count: u32) -> Self {
        self.0.sender_info.sender_packet_count = packet_count;
        self
    }

    pub fn sender_octet_count(mut self, octet_count: u32) -> Self {
        self.0.sender_info.sender_octet_count = octet_count;
        self
    }

    pub fn report_block(mut self, block: ReportBlock) -> RtpResult<Self> {
        block.validate()?;
        self.0.report_blocks.push(block);
        self.0.checked_header()?;
        Ok(self)
    }

    pub fn report_blocks(mut self, blocks: Vec<ReportBlock>) -> RtpResult<Self> {
        if blocks.len() > 31 - self.0.report_blocks.len() {
            return Err(RtpError::TooManyReportBlocks);
        }
        for block in blocks {
            self = self.report_block(block)?;
        }
        Ok(self)
    }

    pub fn extension(mut self, extension_bytes: Bytes) -> RtpResult<Self> {
        self.0.profile_specific_extension = Some(extension_bytes);
        self.0.checked_header()?;
        Ok(self)
    }

    pub fn build(self) -> RtcpSenderReport {
        self.0
    }
}
