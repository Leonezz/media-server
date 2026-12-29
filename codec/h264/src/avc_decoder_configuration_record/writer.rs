use wire_codec::{ByteWriter, WireEncode};

use crate::errors::H264CodecError;

use super::{AvcDecoderConfigurationRecord, SpsExtRelated};

const HIGH_PROFILE_INDICATIONS: [u8; 5] = [100, 110, 122, 144, 244];

impl WireEncode for SpsExtRelated {
    type Error = H264CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = self.validate_header_bounds()?;
        writer.transaction(|w| {
            w.write_u8(u8::from(self.chroma_format_idc) | 0b1111_1100);
            w.write_u8(self.bit_depth_luma_minus8 | 0b1111_1000);
            w.write_u8(self.bit_depth_chroma_minus8 | 0b1111_1000);
            w.write_u8(count);
            for item in self.extensions() {
                let nalu = item.try_to_nalu()?;
                w.try_with_u16_be_len(|inner| nalu.encode(inner))?;
            }
            Ok(())
        })
    }
}

impl WireEncode for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.configuration_version != 1 {
            return Err(H264CodecError::UnknownAvcDecoderConfigurationVersion(
                self.configuration_version,
            ));
        }
        if !matches!(self.length_size_minus_one, 0 | 1 | 3) {
            return Err(H264CodecError::InvalidLengthSizeMinusOne(
                self.length_size_minus_one,
            ));
        }
        let sps_cnt = u8::try_from(self.sequence_parameter_sets.len())
            .ok()
            .filter(|&c| usize::from(c) <= Self::MAX_SEQUENCE_PARAMETER_SETS)
            .ok_or_else(|| H264CodecError::SyntaxError("too many SPS in AvcC".into()))?;
        let pps_cnt = u8::try_from(self.picture_parameter_sets.len())
            .map_err(|_| H264CodecError::SyntaxError("too many PPS in AvcC".into()))?;
        if let Some(sps_ext_related) = &self.sps_ext_related {
            if !HIGH_PROFILE_INDICATIONS.contains(&self.avc_profile_indication) {
                return Err(H264CodecError::SyntaxError(format!(
                    "sps_ext_related is not permitted for avc_profile_indication {}",
                    self.avc_profile_indication
                )));
            }
            sps_ext_related.validate_header_bounds()?;
        }

        writer.transaction(|w| {
            w.write_u8(self.configuration_version);
            w.write_u8(self.avc_profile_indication);
            w.write_u8(self.profile_compatibility);
            w.write_u8(self.avc_level_indication);
            w.write_u8(self.length_size_minus_one | (0b111_111 << 2));
            w.write_u8(sps_cnt | (0b111 << 5));
            for item in &self.sequence_parameter_sets {
                let nalu = item.parameter_set.try_to_nalu()?;
                w.try_with_u16_be_len(|inner| nalu.encode(inner))?;
            }
            w.write_u8(pps_cnt);
            for item in &self.picture_parameter_sets {
                let nalu = item.parameter_set.try_to_nalu()?;
                w.try_with_u16_be_len(|inner| nalu.encode(inner))?;
            }
            if let Some(sps_ext_related) = &self.sps_ext_related {
                sps_ext_related.encode(w)?;
            }
            Ok(())
        })
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        32
    }
}
