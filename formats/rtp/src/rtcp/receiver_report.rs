use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    util::padding::{rtp_need_padding, rtp_write_padding},
};

use super::{
    RtcpPacketSizeTrait, common_header::RtcpCommonHeader, payload_types::RtcpPayloadType,
    report_block::ReportBlock,
};

#[derive(Debug, Default, Clone)]
pub struct RtcpReceiverReport {
    pub header: RtcpCommonHeader,
    pub sender_ssrc: u32,
    pub report_blocks: Vec<ReportBlock>,
    pub profile_specific_extension: Option<Bytes>,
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
        let raw_size = self.raw_encoded_len();
        RtcpCommonHeader {
            version: 2,
            padding: rtp_need_padding(raw_size),
            count: self.report_blocks.len() as u8,
            payload_type: RtcpPayloadType::ReceiverReport,
            length: (self.encoded_len() / 4 - 1) as u16,
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "rtcp_receiver_report")]
#[wire_transient(sender_ssrc, hex)]
#[wire_scope(report_block)]
#[wire_transient(profile_specific_extension)]
struct RtcpReceiverReportSchema;

impl WireInspectWith<RtcpCommonHeader> for RtcpReceiverReport {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtcpReceiverReportSchema::SCHEMA;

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

        let f = &RtcpReceiverReportSchema::F;
        let sender_ssrc = cursor.u32_be(f.sender_ssrc)?;
        let mut report_blocks = Vec::with_capacity(header.count as usize);
        for i in 0..header.count as usize {
            report_blocks.push(cursor.scope_indexed(
                f.report_block,
                i as u32,
                ReportBlock::decode_wire,
            )?);
        }

        let profile_specific_extension = if cursor.peek_up_to(&mut [0u8; 1]) > 0 {
            Some(cursor.remaining_bytes(f.profile_specific_extension))
        } else {
            None
        };

        Ok(Self {
            header,
            sender_ssrc,
            report_blocks,
            profile_specific_extension,
        })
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

    pub fn report_block(mut self, block: ReportBlock) -> Self {
        self.0.report_blocks.push(block);
        self
    }

    pub fn report_blocks(mut self, mut blocks: Vec<ReportBlock>) -> Self {
        self.0.report_blocks.append(&mut blocks);
        self
    }

    pub fn extension(mut self, extension_bytes: Bytes) -> Self {
        self.0.profile_specific_extension = Some(extension_bytes);
        self
    }

    pub fn build(mut self) -> RtpResult<RtcpReceiverReport> {
        if self.0.report_blocks.len() > 31 {
            return Err(RtpError::TooManyReportBlocks);
        }
        self.0.header = self.0.get_header();
        Ok(self.0)
    }
}
