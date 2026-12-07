use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith};

use crate::{
    codec::mpeg4_generic::{
        access_unit::AccessUnitSection, au_header::AuHeaderSection, auxiliary::AuxiliaryData,
        errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp,
    },
    header::RtpHeader,
};

use super::RtpMpeg4GenericPacket;

impl WireDecodeWith<(&RtpMpeg4Fmtp, &RtpHeader)> for RtpMpeg4GenericPacket {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        (param, rtp_header): (&RtpMpeg4Fmtp, &RtpHeader),
    ) -> Result<Self, Self::Error> {
        let au_header = if !param.guess_has_au_headers() {
            None
        } else {
            Some(AuHeaderSection::decode_with(reader, param)?)
        };
        let auxiliary = if param.auxiliary_data_size_length.is_some() {
            Some(AuxiliaryData::decode_with(reader, param)?)
        } else {
            None
        };

        let in_fragment_mode = !rtp_header.marker;
        let au_headers_slice = au_header
            .as_ref()
            .map(|item| item.au_headers.as_slice())
            .unwrap_or(&[]);

        let au_section = AccessUnitSection::decode_with(
            reader,
            (
                au_headers_slice,
                rtp_header.timestamp,
                in_fragment_mode,
                param,
            ),
        )?;
        Ok(Self {
            header: rtp_header.clone(),
            au_header_section: au_header,
            auxiliary_data_section: auxiliary,
            au_section,
        })
    }
}
