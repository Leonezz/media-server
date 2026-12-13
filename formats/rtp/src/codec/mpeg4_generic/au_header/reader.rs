use tokio_util::bytes::Buf;
use wire_codec::{
    BitRead, ByteCursor, ByteReader, MsbBitReader, StructSchema, WireDecodeWith, WireInspectWith,
};

use crate::codec::mpeg4_generic::{
    errors::{RtpMpeg4Error, RtpMpeg4Result},
    parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AuHeader, AuHeaderLayout, AuHeaderSection, AuPosition};

impl AuHeader {
    fn decode_bits<R: BitRead + ?Sized>(
        reader: &mut R,
        layout: AuHeaderLayout,
        position: AuPosition,
    ) -> RtpMpeg4Result<Self> {
        let size = reader.read_bits(layout.size.into())?;
        let index = reader.read_bits(layout.index_width(position).into())?;
        let mut builder = layout.builder(position, size, index)?;
        if layout.cts != 0 && reader.read_bit()? {
            builder = builder.cts_delta(reader.read_signed(layout.cts.into())?)?;
        }
        if layout.dts != 0 && reader.read_bit()? {
            builder = builder.dts_delta(reader.read_signed(layout.dts.into())?)?;
        }
        if layout.rap {
            builder = builder.rap_flag(reader.read_bit()?);
        }
        if layout.state != 0 {
            builder = builder.stream_state(reader.read_bits(layout.state.into())?)?;
        }
        Ok(builder.build())
    }
}

impl WireInspectWith<&RtpMpeg4Fmtp> for AuHeaderSection {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        param: &RtpMpeg4Fmtp,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let layout = AuHeaderLayout::try_from(param)?;
        let mut remaining = cursor.u16_be(f.au_headers_length)?;
        let header_bytes = cursor.bytes(f.au_headers, usize::from(remaining).div_ceil(8))?;
        let mut reader = MsbBitReader::new(&header_bytes);
        let mut headers = Vec::new();
        while remaining != 0 {
            let position = if headers.is_empty() {
                AuPosition::First
            } else {
                AuPosition::Following
            };
            let header = AuHeader::decode_bits(&mut reader, layout, position)?;
            remaining = remaining.checked_sub(header.bits_len()).ok_or_else(|| {
                RtpMpeg4Error::SyntaxError("AU header exceeds declared bit length".into())
            })?;
            headers.push(header);
        }
        Self::try_new(headers)
    }
}

impl WireDecodeWith<&RtpMpeg4Fmtp> for AuHeaderSection {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        param: &RtpMpeg4Fmtp,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, param)
    }
}
