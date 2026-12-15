use wire_codec::{ByteWriter, WireEncode};

use crate::{errors::H264CodecError, nalu::NalUnit};

use super::{AvcDecoderConfigurationRecord, SpsExtRelated};

impl WireEncode for SpsExtRelated {
    type Error = H264CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = self.extension_count()?;
        writer.write_u8(u8::from(self.chroma_format_idc) | 0b1111_1100);
        writer.write_u8(self.bit_depth_luma_minus8 | 0b1111_1000);
        writer.write_u8(self.bit_depth_chroma_minus8 | 0b1111_1000);
        writer.write_u8(count);
        for item in self.extensions() {
            let nalu = NalUnit::from(item);
            writer.try_with_u16_be_len(|w| nalu.encode(w))?;
        }
        Ok(())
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
        writer.write_u8(self.configuration_version);
        writer.write_u8(self.avc_profile_indication);
        writer.write_u8(self.profile_compatibility);
        writer.write_u8(self.avc_level_indication);
        writer.write_u8(self.length_size_minus_one | (0b111_111 << 2));
        let sps_cnt = u8::try_from(self.sequence_parameter_sets.len())
            .ok()
            .filter(|&c| c <= 31)
            .ok_or_else(|| H264CodecError::SyntaxError("too many SPS in AvcC".into()))?;
        writer.write_u8(sps_cnt | (0b111 << 5));
        for item in &self.sequence_parameter_sets {
            let nalu = NalUnit::from(&item.parameter_set);
            writer.try_with_u16_be_len(|w| nalu.encode(w))?;
        }
        let pps_cnt = u8::try_from(self.picture_parameter_sets.len())
            .map_err(|_| H264CodecError::SyntaxError("too many PPS in AvcC".into()))?;
        writer.write_u8(pps_cnt);
        for item in &self.picture_parameter_sets {
            let nalu = NalUnit::from(&item.parameter_set);
            writer.try_with_u16_be_len(|w| nalu.encode(w))?;
        }
        if let Some(sps_ext_related) = &self.sps_ext_related {
            if ![100, 110, 122, 144, 244].contains(&self.avc_profile_indication) {
                return Err(H264CodecError::SyntaxError(format!(
                    "sps_ext_related is not permitted for avc_profile_indication {}",
                    self.avc_profile_indication
                )));
            }
            sps_ext_related.encode(writer)?;
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        32
    }
}
