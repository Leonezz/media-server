use wire_codec::{ByteWriter, WireEncode, WireEncodeWith};

use crate::codec::mpeg4_generic::{errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp};

use super::RtpMpeg4GenericPacket;

impl WireEncodeWith<&RtpMpeg4Fmtp> for RtpMpeg4GenericPacket {
    type Error = RtpMpeg4Error;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        params: &RtpMpeg4Fmtp,
    ) -> Result<(), Self::Error> {
        let payload = self.encode_payload(params)?;
        crate::packet::RtpTrivialPacket::new(self.header.clone(), payload).encode(writer)?;
        Ok(())
    }

    #[inline]
    fn encoded_size_hint_with(&self, ctx: &&RtpMpeg4Fmtp) -> usize {
        self.encoded_len(ctx)
    }
}
