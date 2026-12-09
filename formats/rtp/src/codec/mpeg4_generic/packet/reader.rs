use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

use crate::{
    codec::mpeg4_generic::{
        access_unit::AccessUnitSection, au_header::AuHeaderSection, auxiliary::AuxiliaryData,
        errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp,
    },
    header::RtpHeader,
};

use super::RtpMpeg4GenericPacket;

#[derive(WireSchema)]
#[wire(name = "rtp_mpeg4_generic_packet")]
#[wire_scope(au_header_section)]
#[wire_scope(auxiliary_data_section)]
#[wire_scope(au_section)]
struct RtpMpeg4GenericPacketSchema;

impl WireInspectWith<(&RtpMpeg4Fmtp, &RtpHeader)> for RtpMpeg4GenericPacket {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &RtpMpeg4GenericPacketSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (param, rtp_header): (&RtpMpeg4Fmtp, &RtpHeader),
    ) -> Result<Self, Self::Error> {
        let f = &RtpMpeg4GenericPacketSchema::F;
        let au_header = if !param.guess_has_au_headers() {
            None
        } else {
            Some(cursor.scope(f.au_header_section, |c| {
                AuHeaderSection::decode_wire_with(c, param)
            })?)
        };
        let auxiliary = if param.auxiliary_data_size_length.is_some() {
            Some(cursor.scope(f.auxiliary_data_section, |c| {
                AuxiliaryData::decode_wire_with(c, param)
            })?)
        } else {
            None
        };

        let in_fragment_mode = !rtp_header.marker;
        let au_headers_slice = au_header
            .as_ref()
            .map(|item| item.au_headers.as_slice())
            .unwrap_or(&[]);

        let au_section = cursor.scope(f.au_section, |c| {
            AccessUnitSection::decode_wire_with(
                c,
                (
                    au_headers_slice,
                    rtp_header.timestamp,
                    in_fragment_mode,
                    param,
                ),
            )
        })?;
        Ok(Self {
            header: rtp_header.clone(),
            au_header_section: au_header,
            auxiliary_data_section: auxiliary,
            au_section,
        })
    }
}

impl WireDecodeWith<(&RtpMpeg4Fmtp, &RtpHeader)> for RtpMpeg4GenericPacket {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: (&RtpMpeg4Fmtp, &RtpHeader),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}
