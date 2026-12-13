use crate::codec::mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp;

use super::AuxiliaryData;

impl AuxiliaryData {
    pub fn encoded_len(&self, param: &RtpMpeg4Fmtp) -> usize {
        if let Some(length_bits) = param.auxiliary_data_size_length
            && length_bits > 0
        {
            let available_bits = (self.data.len() as u64).saturating_mul(8);
            return (length_bits.min(64) + self.auxiliary_data_size.min(available_bits)).div_ceil(8)
                as usize;
        }
        0
    }
}
