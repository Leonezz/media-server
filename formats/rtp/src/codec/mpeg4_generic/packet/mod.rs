pub mod packet_size;
pub mod packetizer;
pub mod reader;
pub mod sequencer;
pub mod writer;

use tokio_util::bytes::BytesMut;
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
#[wire(name = "rtp_mpeg4_generic_packet")]
pub struct RtpMpeg4GenericPacket {
    #[wire(skip)]
    pub header: RtpHeader,
    pub au_header_section: Option<AuHeaderSection>,
    pub auxiliary_data_section: Option<AuxiliaryData>,
    pub au_section: AccessUnitSection,
}

impl TryFrom<(RtpTrivialPacket, &RtpMpeg4Fmtp)> for RtpMpeg4GenericPacket {
    type Error = RtpMpeg4Error;

    fn try_from(value: (RtpTrivialPacket, &RtpMpeg4Fmtp)) -> Result<Self, Self::Error> {
        let (rtp_trivial_packet, params) = value;
        Self::decode_with_from_bytes(
            rtp_trivial_packet.payload,
            (params, &rtp_trivial_packet.header),
        )
    }
}

impl TryFrom<(RtpMpeg4GenericPacket, &RtpMpeg4Fmtp)> for RtpTrivialPacket {
    type Error = RtpMpeg4Error;

    fn try_from(value: (RtpMpeg4GenericPacket, &RtpMpeg4Fmtp)) -> Result<Self, Self::Error> {
        let (packet, params) = value;
        let cap = packet.payload_encoded_len(params);
        let mut buf = BytesMut::with_capacity(cap);
        {
            let mut writer = ByteWriter::new(&mut buf);
            if let Some(au_header) = packet.au_header_section.as_ref() {
                au_header.encode_with(&mut writer, params)?;
            }
            if let Some(auxiliary) = packet.auxiliary_data_section.as_ref() {
                auxiliary.encode_with(&mut writer, params)?;
            }
            packet.au_section.encode(&mut writer)?;
        }
        Ok(Self {
            header: packet.header,
            payload: buf.freeze(),
        })
    }
}
