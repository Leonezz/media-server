use wire_codec::{BitWrite, ByteWriter, MsbBitWriter, WireEncodeWith};

use crate::codec::mpeg4_generic::{
    errors::{RtpMpeg4Error, RtpMpeg4Result},
    parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AuHeader, AuHeaderLayout, AuHeaderSection};

impl AuHeader {
    fn encode_bits(&self, writer: &mut MsbBitWriter) -> RtpMpeg4Result<()> {
        let layout = self.layout;
        if let Some(value) = self.au_size {
            writer.write_bits(layout.size.into(), value)?;
        }
        if let Some(value) = self.au_index.or(self.au_index_delta) {
            writer.write_bits(layout.index_width(self.position).into(), value)?;
        }
        for (width, delta) in [(layout.cts, self.cts_delta), (layout.dts, self.dts_delta)] {
            if width != 0 {
                writer.write_bit(delta.is_some());
                if let Some(value) = delta {
                    writer.write_signed(width.into(), value)?;
                }
            }
        }
        if let Some(flag) = self.rap_flag {
            writer.write_bit(flag);
        }
        if let Some(value) = self.stream_state {
            writer.write_bits(layout.state.into(), value)?;
        }
        Ok(())
    }
}

impl WireEncodeWith<&RtpMpeg4Fmtp> for AuHeaderSection {
    type Error = RtpMpeg4Error;

    fn encode_with(&self, writer: &mut ByteWriter<'_>, param: &RtpMpeg4Fmtp) -> RtpMpeg4Result<()> {
        if self.au_headers[0].layout != AuHeaderLayout::try_from(param)? {
            return Err(RtpMpeg4Error::SyntaxError(
                "AU section layout differs from FMTP".into(),
            ));
        }
        let mut bits = MsbBitWriter::with_capacity(self.encoded_len() - 2);
        for header in &self.au_headers {
            header.encode_bits(&mut bits)?;
        }
        debug_assert_eq!(bits.bits_written(), usize::from(self.au_headers_length));
        writer.write_u16_be(self.au_headers_length);
        writer.write_slice(&bits.into_vec());
        Ok(())
    }

    fn encoded_size_hint_with(&self, _: &&RtpMpeg4Fmtp) -> usize {
        self.encoded_len()
    }
}
