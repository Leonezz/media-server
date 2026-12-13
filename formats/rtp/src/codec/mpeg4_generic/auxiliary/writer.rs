use wire_codec::{BitWrite, ByteWriter, MsbBitWriter, WireEncodeWith};

use crate::codec::mpeg4_generic::{errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp};

use super::AuxiliaryData;

impl WireEncodeWith<&RtpMpeg4Fmtp> for AuxiliaryData {
    type Error = RtpMpeg4Error;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        param: &RtpMpeg4Fmtp,
    ) -> Result<(), Self::Error> {
        let auxiliary_data_size_length = param.auxiliary_width()?;
        if auxiliary_data_size_length == 0 {
            return Err(RtpMpeg4Error::AuxiliaryDataEmpty);
        }

        if self.auxiliary_data_size.div_ceil(8) > self.data.len() as u64 {
            return Err(RtpMpeg4Error::SyntaxError("missing auxiliary data".into()));
        }
        let mut bw = MsbBitWriter::with_capacity(self.encoded_len(param));
        bw.write_bits(auxiliary_data_size_length, self.auxiliary_data_size)?;
        let full_bytes = (self.auxiliary_data_size / 8) as usize;
        let rem_bits = (self.auxiliary_data_size % 8) as u32;
        let take_full = full_bytes.min(self.data.len());
        bw.write_bytes(&self.data[..take_full])?;
        if rem_bits > 0 && take_full < self.data.len() {
            let tail = self.data[take_full] & ((1u8 << rem_bits) - 1);
            bw.write_bits(rem_bits, tail as u64)?;
        }
        writer.write_slice(&bw.into_vec());
        Ok(())
    }

    #[inline]
    fn encoded_size_hint_with(&self, ctx: &&RtpMpeg4Fmtp) -> usize {
        self.encoded_len(ctx)
    }
}
