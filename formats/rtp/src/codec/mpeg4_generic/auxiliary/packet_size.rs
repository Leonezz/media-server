use num::ToPrimitive;

use crate::codec::mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp;

use super::AuxiliaryData;

impl AuxiliaryData {
    pub fn encoded_len(&self, param: &RtpMpeg4Fmtp) -> usize {
        if let Some(length_bits) = param.auxiliary_data_size_length
            && length_bits > 0
        {
            return (length_bits + self.auxiliary_data_size)
                .div_ceil(8)
                .to_usize()
                .expect("integer overflow usize");
        }
        0
    }
}
