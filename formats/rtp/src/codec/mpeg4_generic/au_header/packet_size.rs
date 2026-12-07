use num::ToPrimitive;

use crate::codec::mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp;

use super::{AuHeader, AuHeaderSection};

impl AuHeader {
    pub fn bits_len(&self, param: &RtpMpeg4Fmtp) -> usize {
        let mut result = 0_u64;
        if let Some(size_length) = param.size_length
            && size_length > 0
            && self.au_size.is_some()
        {
            result += size_length;
        }
        if let Some(index_length) = param.index_length
            && index_length > 0
            && self.au_index.is_some()
        {
            result += index_length;
        }
        if let Some(index_delta_length) = param.index_delta_length
            && index_delta_length > 0
            && self.au_index_delta.is_some()
        {
            result += index_delta_length;
        }
        if let Some(cts_delta_length) = param.cts_delta_length
            && cts_delta_length > 0
        {
            result += if self.cts_delta.is_some() {
                cts_delta_length + 1
            } else {
                1
            };
        }
        if let Some(dts_delta_length) = param.dts_delta_length
            && dts_delta_length > 0
        {
            result += if self.dts_delta.is_some() {
                dts_delta_length + 1
            } else {
                1
            };
        }
        if let Some(rap) = param.random_access_indication
            && rap
        {
            result += 1;
        }
        if let Some(stream_state_indication) = param.stream_state_indication
            && stream_state_indication > 0
            && self.stream_state.is_some()
        {
            result += stream_state_indication;
        }

        result.to_usize().expect("integer overflow usize")
    }
}

impl AuHeaderSection {
    pub fn encoded_len(&self, param: &RtpMpeg4Fmtp) -> usize {
        let au_header_bits_cnt: usize = self
            .au_headers
            .iter()
            .map(|item| item.bits_len(param))
            .sum();
        au_header_bits_cnt.div_ceil(8) + 2
    }
}
