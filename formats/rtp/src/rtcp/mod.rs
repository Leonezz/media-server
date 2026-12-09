use app::RtcpAppPacket;
use bye::RtcpByePacket;
use common_header::RtcpCommonHeader;
use feedback::RtcpFeedbackPacket;
use payload_types::RtcpPayloadType;
use receiver_report::RtcpReceiverReport;
use report_block::ReportBlock;
use sdes::RtcpSourceDescriptionPacket;
use sender_report::{RtcpSenderReport, SenderInfo};
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireDecodeWith, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{errors::RtpError, util::padding::rtp_get_padding_size};

pub mod app;
pub mod bye;
pub mod common_header;
pub mod compound_packet;
pub mod feedback;
pub mod framed;
pub mod payload_types;
pub mod receiver_report;
pub mod report_block;
pub mod sdes;
pub mod sender_report;
pub mod simple_ntp;

pub trait RtcpPacketSizeTrait {
    fn raw_encoded_len(&self) -> usize;

    #[inline]
    fn encoded_len(&self) -> usize {
        let raw = self.raw_encoded_len();
        raw + rtp_get_padding_size(raw)
    }

    fn get_header(&self) -> RtcpCommonHeader;
}

pub trait RtcpPacketTrait {
    fn sender_ssrc(&self) -> Option<u32>;
    fn csrc_list(&self) -> Vec<u32>;
    fn payload_type(&self) -> RtcpPayloadType;
    fn sender_info(&self) -> Option<SenderInfo>;
    fn report_blocks(&self) -> Option<Vec<ReportBlock>>;
    fn sde_chunks(&self) -> Option<Vec<sdes::SDESChunk>>;
}

#[derive(Debug, Clone)]
pub enum RtcpPacket {
    SenderReport(RtcpSenderReport),
    ReceiverReport(RtcpReceiverReport),
    SourceDescription(RtcpSourceDescriptionPacket),
    Bye(RtcpByePacket),
    App(RtcpAppPacket),
    TransportFeedback(RtcpFeedbackPacket),
    PayloadFeedback(RtcpFeedbackPacket),
}

impl RtcpPacket {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        <Self as RtcpPacketSizeTrait>::encoded_len(self)
    }

    fn decode_unpadded_cursor<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, RtpError> {
        match header.payload_type {
            RtcpPayloadType::SenderReport => Ok(Self::SenderReport(
                RtcpSenderReport::decode_wire_with(cursor, header)?,
            )),
            RtcpPayloadType::ReceiverReport => Ok(Self::ReceiverReport(
                RtcpReceiverReport::decode_wire_with(cursor, header)?,
            )),
            RtcpPayloadType::SourceDescription => Ok(Self::SourceDescription(
                RtcpSourceDescriptionPacket::decode_wire_with(cursor, header)?,
            )),
            RtcpPayloadType::Bye => Ok(Self::Bye(RtcpByePacket::decode_wire_with(cursor, header)?)),
            RtcpPayloadType::App => Ok(Self::App(RtcpAppPacket::decode_wire_with(cursor, header)?)),
            RtcpPayloadType::TransportLayerFeedback => Ok(Self::TransportFeedback(
                RtcpFeedbackPacket::decode_wire_with(cursor, header)?,
            )),
            RtcpPayloadType::PayloadSpecificFeedback => Ok(Self::PayloadFeedback(
                RtcpFeedbackPacket::decode_wire_with(cursor, header)?,
            )),
        }
    }
}

impl RtcpPacketTrait for RtcpPacket {
    fn payload_type(&self) -> RtcpPayloadType {
        match self {
            RtcpPacket::SenderReport(_) => RtcpPayloadType::SenderReport,
            RtcpPacket::ReceiverReport(_) => RtcpPayloadType::ReceiverReport,
            RtcpPacket::SourceDescription(_) => RtcpPayloadType::SourceDescription,
            RtcpPacket::Bye(_) => RtcpPayloadType::Bye,
            RtcpPacket::App(_) => RtcpPayloadType::App,
            RtcpPacket::TransportFeedback(_) => RtcpPayloadType::TransportLayerFeedback,
            RtcpPacket::PayloadFeedback(_) => RtcpPayloadType::PayloadSpecificFeedback,
        }
    }

    fn sender_ssrc(&self) -> Option<u32> {
        match self {
            RtcpPacket::ReceiverReport(packet) => Some(packet.sender_ssrc),
            RtcpPacket::SenderReport(packet) => Some(packet.sender_ssrc),
            RtcpPacket::SourceDescription(_) => None,
            RtcpPacket::Bye(_) => None,
            RtcpPacket::App(packet) => Some(packet.ssrc),
            RtcpPacket::TransportFeedback(packet) | RtcpPacket::PayloadFeedback(packet) => {
                Some(packet.sender_ssrc())
            }
        }
    }

    fn csrc_list(&self) -> Vec<u32> {
        match self {
            RtcpPacket::ReceiverReport(packet) => {
                packet.report_blocks.iter().map(|item| item.ssrc).collect()
            }
            RtcpPacket::SenderReport(packet) => {
                packet.report_blocks.iter().map(|item| item.ssrc).collect()
            }
            RtcpPacket::SourceDescription(packet) => {
                packet.chunks.iter().map(|item| item.ssrc).collect()
            }
            RtcpPacket::Bye(packet) => packet.ssrc_list.clone(),
            RtcpPacket::App(_) => vec![],
            RtcpPacket::TransportFeedback(packet) | RtcpPacket::PayloadFeedback(packet) => {
                vec![packet.media_ssrc()]
            }
        }
    }

    fn report_blocks(&self) -> Option<Vec<ReportBlock>> {
        match self {
            RtcpPacket::ReceiverReport(packet) => Some(packet.report_blocks.clone()),
            RtcpPacket::SenderReport(packet) => Some(packet.report_blocks.clone()),
            _ => None,
        }
    }

    fn sender_info(&self) -> Option<SenderInfo> {
        match self {
            RtcpPacket::SenderReport(packet) => Some(packet.sender_info.clone()),
            _ => None,
        }
    }

    fn sde_chunks(&self) -> Option<Vec<sdes::SDESChunk>> {
        match self {
            RtcpPacket::SourceDescription(packet) => Some(packet.chunks.clone()),
            _ => None,
        }
    }
}

impl RtcpPacketSizeTrait for RtcpPacket {
    fn raw_encoded_len(&self) -> usize {
        match self {
            RtcpPacket::SenderReport(packet) => packet.raw_encoded_len(),
            RtcpPacket::ReceiverReport(packet) => packet.raw_encoded_len(),
            RtcpPacket::SourceDescription(packet) => packet.raw_encoded_len(),
            RtcpPacket::Bye(packet) => packet.raw_encoded_len(),
            RtcpPacket::App(packet) => packet.raw_encoded_len(),
            RtcpPacket::TransportFeedback(packet) | RtcpPacket::PayloadFeedback(packet) => {
                packet.raw_encoded_len()
            }
        }
    }

    fn get_header(&self) -> RtcpCommonHeader {
        match self {
            RtcpPacket::SenderReport(packet) => packet.get_header(),
            RtcpPacket::ReceiverReport(packet) => packet.get_header(),
            RtcpPacket::SourceDescription(packet) => packet.get_header(),
            RtcpPacket::Bye(packet) => packet.get_header(),
            RtcpPacket::App(packet) => packet.get_header(),
            RtcpPacket::TransportFeedback(packet) | RtcpPacket::PayloadFeedback(packet) => {
                packet.get_header()
            }
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "rtcp_packet")]
#[wire_scope(common_header)]
#[wire_scope(body)]
#[wire_transient(raw_payload)]
struct RtcpPacketSchema;

impl WireInspectWith<RtcpCommonHeader> for RtcpPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtcpPacketSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        let f = &RtcpPacketSchema::F;
        let bytes_remaining = (header.length as usize) * 4;
        cursor.sub_bytes(f.body, bytes_remaining, |sub| {
            if header.padding && sub.peek_up_to(&mut [0u8; 1]) > 0 {
                let raw = sub.remaining_bytes(f.raw_payload);
                let padding_bytes = *raw.last().unwrap() as usize;
                if padding_bytes == 0 || padding_bytes > raw.len() {
                    return Err(RtpError::BadPaddingSize(padding_bytes));
                }
                let unpadded = raw.slice(..raw.len() - padding_bytes);
                return Self::decode_unpadded_cursor(&mut ByteReader::from_bytes(unpadded), header);
            }

            Self::decode_unpadded_cursor(sub, header)
        })
    }
}

impl WireDecodeWith<RtcpCommonHeader> for RtcpPacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: RtcpCommonHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireInspect for RtcpPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtcpPacketSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtcpPacketSchema::F;
        let header = cursor.scope(f.common_header, RtcpCommonHeader::decode_wire)?;
        Self::decode_wire_with(cursor, header)
    }
}

impl WireDecode for RtcpPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtcpPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            RtcpPacket::SenderReport(packet) => packet.encode(writer),
            RtcpPacket::ReceiverReport(packet) => packet.encode(writer),
            RtcpPacket::SourceDescription(packet) => packet.encode(writer),
            RtcpPacket::Bye(packet) => packet.encode(writer),
            RtcpPacket::App(packet) => packet.encode(writer),
            RtcpPacket::TransportFeedback(packet) | RtcpPacket::PayloadFeedback(packet) => {
                packet.encode(writer)
            }
        }
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
