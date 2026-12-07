use std::io;

use utils::traits::writer::WriteTo;
use wire_codec::{ByteWriter, WireEncode};

use crate::{errors::H264CodecError, nalu::NalUnit};

use super::{AvcDecoderConfigurationRecord, SpsExtRelated};

impl WireEncode for SpsExtRelated {
    type Error = H264CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(u8::from(self.chroma_format_idc) | 0b1111_1100);
        writer.write_u8((self.bit_depth_luma_minus8 & 0b111) | 0b1111_1000);
        writer.write_u8((self.bit_depth_chroma_minus8 & 0b111) | 0b1111_1000);
        let ext_cnt = u8::try_from(self.sequence_parameter_set_ext.len()).map_err(|_| {
            H264CodecError::SyntaxError("too many sequence_parameter_set_ext".into())
        })?;
        writer.write_u8(ext_cnt);
        for item in &self.sequence_parameter_set_ext {
            let nalu = NalUnit::from(&item.parameter_set);
            writer.try_with_u16_be_len(|w| nalu.encode(w))?;
        }
        Ok(())
    }
}

impl WireEncode for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.configuration_version);
        writer.write_u8(self.avc_profile_indication);
        writer.write_u8(self.profile_compatibility);
        writer.write_u8(self.avc_level_indication);
        writer.write_u8((self.length_size_minus_one & 0b11) | (0b111_111 << 2));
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
            sps_ext_related.encode(writer)?;
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        32
    }
}

// Temporary legacy compatibility shim (removed in PR-2)
impl<W: io::Write> WriteTo<W> for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;

    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        let bytes = self.encode_to_bytes()?;
        writer.write_all(&bytes)?;
        Ok(())
    }
}
