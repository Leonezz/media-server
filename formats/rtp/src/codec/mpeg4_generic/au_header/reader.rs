use num::ToPrimitive;
use tokio_util::bytes::Buf;
use wire_codec::{
    BitRead, ByteCursor, ByteReader, MsbBitReader, StructSchema, WireDecodeWith, WireInspectWith,
    WireSchema,
};

use crate::codec::mpeg4_generic::{
    errors::{RtpMpeg4Error, RtpMpeg4Result},
    parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AuHeader, AuHeaderSection};

impl AuHeader {
    pub fn decode_bits<R: BitRead + ?Sized>(
        reader: &mut R,
        (param, is_first): (&RtpMpeg4Fmtp, bool),
    ) -> RtpMpeg4Result<Self> {
        let mut result = Self::default();
        let mut bits_cnt = 0;
        if let Some(size_length) = param.size_length
            && size_length > 0
        {
            result.au_size =
                Some(reader.read_bits(size_length.to_u32().expect("integer overflow u32"))?);
            bits_cnt += size_length;
        }
        if is_first {
            if let Some(au_index_length) = param.index_length
                && au_index_length > 0
            {
                let au_index =
                    reader.read_bits(au_index_length.to_u32().expect("integer overflow u32"))?;
                result.au_index = Some(au_index);
                bits_cnt += au_index_length;
            }
        } else if let Some(au_index_delta_length) = param.index_delta_length
            && au_index_delta_length > 0
        {
            result.au_index_delta = Some(
                reader.read_bits(
                    au_index_delta_length
                        .to_u32()
                        .expect("integer overflow u32"),
                )?,
            );
            bits_cnt += au_index_delta_length;
        }

        if let Some(cts_delta_length) = param.cts_delta_length
            && cts_delta_length > 0
        {
            let cts_flag = reader.read_bit()?;
            bits_cnt += 1;
            if cts_flag && is_first {
                return Err(RtpMpeg4Error::SyntaxError(
                    "got cts_flag being true with the first au".to_owned(),
                ));
            }
            if cts_flag {
                result.cts_delta = Some(
                    reader.read_bits(cts_delta_length.to_u32().expect("integer overflow u32"))?,
                );
                bits_cnt += cts_delta_length;
            }
        }

        if let Some(dts_delta_length) = param.dts_delta_length
            && dts_delta_length > 0
        {
            let dts_flag = reader.read_bit()?;
            bits_cnt += 1;
            if dts_flag {
                result.dts_delta = Some(
                    reader.read_bits(dts_delta_length.to_u32().expect("integer overflow u32"))?,
                );
                bits_cnt += dts_delta_length;
            }
        }

        if let Some(rap_indicator) = param.random_access_indication
            && rap_indicator
        {
            result.rap_flag = Some(reader.read_bit()?);
            bits_cnt += 1;
        }

        if let Some(stream_state_indicator) = param.stream_state_indication {
            result.stream_state = Some(
                reader.read_bits(
                    stream_state_indicator
                        .to_u32()
                        .expect("integer overflow u32"),
                )?,
            );
            bits_cnt += stream_state_indicator;
        }

        result.bits_cnt = bits_cnt;
        Ok(result)
    }
}

#[derive(WireSchema)]
#[wire(name = "au_header_section")]
#[wire_transient(au_headers_length)]
#[wire_transient(au_headers)]
struct AuHeaderSectionSchema;

impl WireInspectWith<&RtpMpeg4Fmtp> for AuHeaderSection {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &AuHeaderSectionSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        param: &RtpMpeg4Fmtp,
    ) -> Result<Self, Self::Error> {
        let f = &AuHeaderSectionSchema::F;
        let au_headers_length = cursor.u16_be(f.au_headers_length)? as u64;
        let header_bytes = cursor.bytes(f.au_headers, (au_headers_length as usize).div_ceil(8))?;
        let mut bit_reader = MsbBitReader::new(&header_bytes);
        let mut headers = Vec::new();
        let mut bits_read = 0;
        while bits_read < au_headers_length {
            let header = AuHeader::decode_bits(&mut bit_reader, (param, bits_read == 0))?;
            bits_read += header.bits_cnt;
            headers.push(header);
        }

        Ok(Self {
            au_headers_length,
            au_headers: headers,
        })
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
