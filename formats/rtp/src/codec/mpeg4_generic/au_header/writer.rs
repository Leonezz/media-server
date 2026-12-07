use num::ToPrimitive;
use wire_codec::{BitWrite, ByteWriter, MsbBitWriter, WireEncodeWith};

use crate::codec::mpeg4_generic::{
    errors::{RtpMpeg4Error, RtpMpeg4Result},
    parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AuHeader, AuHeaderSection};

impl AuHeader {
    pub fn encode_bits<W: BitWrite + ?Sized>(
        &self,
        writer: &mut W,
        param: &RtpMpeg4Fmtp,
        is_first: bool,
    ) -> RtpMpeg4Result<()> {
        if let Some(size_length) = param.size_length
            && size_length > 0
            && let Some(au_size) = self.au_size
        {
            writer.write_bits(size_length.to_u32().unwrap(), au_size)?;
        }

        if is_first {
            if let Some(au_index_length) = param.index_length
                && au_index_length > 0
                && let Some(au_index) = self.au_index
            {
                writer.write_bits(au_index_length.to_u32().unwrap(), au_index)?;
            }
        } else if let Some(au_index_delta_length) = param.index_delta_length
            && au_index_delta_length > 0
            && let Some(au_index_delta) = self.au_index_delta
        {
            writer.write_bits(au_index_delta_length.to_u32().unwrap(), au_index_delta)?;
        }

        if let Some(cts_delta_length) = param.cts_delta_length
            && cts_delta_length > 0
        {
            if is_first {
                writer.write_bit(false);
            } else if let Some(cts_delta) = self.cts_delta {
                writer.write_bit(true);
                writer.write_bits(cts_delta_length.to_u32().unwrap(), cts_delta)?;
            } else {
                writer.write_bit(false);
            }
        }

        if let Some(dts_delta_length) = param.dts_delta_length
            && dts_delta_length > 0
        {
            if let Some(dts_delta) = self.dts_delta {
                writer.write_bit(true);
                writer.write_bits(dts_delta_length.to_u32().unwrap(), dts_delta)?;
            } else {
                writer.write_bit(false);
            }
        }

        if param.random_access_indication.unwrap_or(false) {
            writer.write_bit(self.rap_flag.unwrap_or(false));
        }

        if let Some(stream_state_indicator) = param.stream_state_indication
            && stream_state_indicator > 0
            && let Some(stream_state) = self.stream_state
        {
            writer.write_bits(stream_state_indicator.to_u32().unwrap(), stream_state)?;
        }

        Ok(())
    }
}

impl WireEncodeWith<&RtpMpeg4Fmtp> for AuHeaderSection {
    type Error = RtpMpeg4Error;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        param: &RtpMpeg4Fmtp,
    ) -> Result<(), Self::Error> {
        writer.write_u16_be(self.au_headers_length as u16);
        let mut bw = MsbBitWriter::with_capacity((self.au_headers_length as usize).div_ceil(8));
        for (idx, header) in self.au_headers.iter().enumerate() {
            header.encode_bits(&mut bw, param, idx == 0)?;
        }
        writer.write_slice(&bw.into_vec());
        Ok(())
    }

    #[inline]
    fn encoded_size_hint_with(&self, ctx: &&RtpMpeg4Fmtp) -> usize {
        self.encoded_len(ctx)
    }
}
