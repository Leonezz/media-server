use crate::codec::mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp;

use super::RtpMpeg4GenericPacket;

impl RtpMpeg4GenericPacket {
    pub fn payload_encoded_len(&self, param: &RtpMpeg4Fmtp) -> usize {
        self.au_header_section
            .as_ref()
            .map_or(0, |h| h.encoded_len())
            + self
                .auxiliary_data_section
                .as_ref()
                .map_or(0, |a| a.encoded_len(param))
            + self.au_section.encoded_len()
    }

    pub fn encoded_len(&self, param: &RtpMpeg4Fmtp) -> usize {
        let size = self.header.encoded_len() + self.payload_encoded_len(param);
        size + crate::util::padding::rtp_get_padding_size(size)
    }
}
