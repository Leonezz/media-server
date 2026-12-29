use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    util::padding::rtp_write_padding,
};

use super::{
    RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType,
    report_block::ReportBlock,
};

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtcp_receiver_report", spec = media_standards::RFC3550, syntax = "6.4.2")]
pub struct RtcpReceiverReport {
    /// SSRC of the receiver originating this reception report.
    #[wire(domain = Identifier, hex)]
    pub sender_ssrc: u32,
    /// Indexed per-source reception statistics blocks (0..=31, count given by common header RC).
    #[wire(domain = Structure, rename = "report_block")]
    report_blocks: Vec<ReportBlock>,
    /// Optional profile-specific extension bytes remaining after the reception report blocks.
    #[wire(domain = Opaque)]
    profile_specific_extension: Option<Bytes>,
}

impl RtcpPacketSizeTrait for RtcpReceiverReport {
    fn raw_encoded_len(&self) -> usize {
        RtcpCommonHeader::LEN
            + 4
            + self.report_blocks.len() * ReportBlock::LEN
            + self
                .profile_specific_extension
                .as_ref()
                .map_or(0, |extension| extension.len())
    }

    fn get_header(&self) -> RtcpCommonHeader {
        self.checked_header().expect("validated RTCP report")
    }
}

impl WireInspectWith<RtcpCommonHeader> for RtcpReceiverReport {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        if header.payload_type != RtcpPayloadType::ReceiverReport {
            return Err(RtpError::WrongPayloadType(format!(
                "expect receiver report payload type but got {:?} instead",
                header.payload_type
            )));
        }

        let f = &Self::F;
        let sender_ssrc = cursor.u32_be(f.sender_ssrc)?;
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
            report_blocks,
            profile_specific_extension,
        };
        report.checked_header()?;
        Ok(report)
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpReceiverReport {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for RtcpReceiverReport {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let raw_size = self.raw_encoded_len();
        self.get_header().encode(writer)?;
        writer.write_u32_be(self.sender_ssrc);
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
pub struct RtcpReceiverReportBuilder(RtcpReceiverReport);

impl RtcpReceiverReport {
    fn checked_header(&self) -> RtpResult<RtcpCommonHeader> {
        RtcpCommonHeader::report(
            RtcpPayloadType::ReceiverReport,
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

    pub fn builder() -> RtcpReceiverReportBuilder {
        RtcpReceiverReportBuilder::new()
    }
}

impl RtcpReceiverReportBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn ssrc(mut self, ssrc: u32) -> Self {
        self.0.sender_ssrc = ssrc;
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

    pub fn build(self) -> RtcpReceiverReport {
        self.0
    }
}
