pub mod packet_size;
pub mod packetizer;
pub mod reader;
pub mod sequencer;
pub mod writer;

use bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireDecodeWith, WireEncode, WireEncodeWith, WireSchema};

use crate::{
    codec::mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp, header::RtpHeader,
    packet::RtpTrivialPacket,
};

use super::{
    access_unit::AccessUnitSection, au_header::AuHeaderSection, auxiliary::AuxiliaryData,
    errors::RtpMpeg4Error,
};

#[derive(Debug, WireSchema)]
#[wire(name = "rtp_mpeg4_generic_packet", spec = media_standards::RFC3640, syntax = "3.2")]
pub struct RtpMpeg4GenericPacket {
    #[wire(skip)]
    pub header: RtpHeader,
    /// Optional AU header section present when negotiated fmtp enables any AU-header field.
    #[wire(domain = Structure)]
    pub au_header_section: Option<AuHeaderSection>,
    /// Optional auxiliary data section present when auxiliaryDataSizeLength is configured in fmtp.
    #[wire(domain = Structure)]
    pub auxiliary_data_section: Option<AuxiliaryData>,
    /// Access unit data section holding either one or more complete access units or a single AU fragment.
    #[wire(domain = Structure)]
    pub au_section: AccessUnitSection,
}

impl TryFrom<(RtpTrivialPacket, &RtpMpeg4Fmtp)> for RtpMpeg4GenericPacket {
    type Error = RtpMpeg4Error;

    fn try_from(value: (RtpTrivialPacket, &RtpMpeg4Fmtp)) -> Result<Self, Self::Error> {
        let (rtp_trivial_packet, params) = value;
        Self::decode_with_exact(
            rtp_trivial_packet.payload,
            (params, &rtp_trivial_packet.header),
        )
    }
}

impl TryFrom<(RtpMpeg4GenericPacket, &RtpMpeg4Fmtp)> for RtpTrivialPacket {
    type Error = RtpMpeg4Error;

    fn try_from(value: (RtpMpeg4GenericPacket, &RtpMpeg4Fmtp)) -> Result<Self, Self::Error> {
        let (packet, params) = value;
        let payload = packet.encode_payload(params)?;
        Ok(Self::new(packet.header, payload))
    }
}

impl RtpMpeg4GenericPacket {
    fn encode_payload(&self, params: &RtpMpeg4Fmtp) -> Result<Bytes, RtpMpeg4Error> {
        let mut buf = BytesMut::with_capacity(self.payload_encoded_len(params));
        let mut writer = ByteWriter::new(&mut buf);
        if let Some(au_header) = &self.au_header_section {
            au_header.encode_with(&mut writer, params)?;
        }
        if let Some(auxiliary) = &self.auxiliary_data_section {
            auxiliary.encode_with(&mut writer, params)?;
        }
        self.au_section.encode(&mut writer)?;
        Ok(buf.freeze())
    }
}
