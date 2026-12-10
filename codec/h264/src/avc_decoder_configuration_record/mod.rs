use num::ToPrimitive;
use wire_codec::WireSchema;

use crate::{
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    sps_ext::SpsExt,
};

pub mod reader;
pub mod writer;

#[derive(Debug, Clone)]
pub struct ParameterSetInAvcDecoderConfigurationRecord<T> {
    pub sequence_parameter_set_length: u16, // u(16)
    // pub nalu: NalUnit,
    pub parameter_set: T,
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sps_ext_related")]
#[wire_scope(chroma_format_byte)]
#[wire_scope(bit_depth_luma_byte)]
#[wire_scope(bit_depth_chroma_byte)]
#[wire_transient(nalu_length, unit = "bytes")]
#[wire_transient(nalu_bytes)]
pub struct SpsExtRelated {
    #[allow(unused)]
    reserved_6_bits_1: u8, // u(6), equal to 1
    pub chroma_format_idc: ChromaFormatIdc, // u(2)
    #[allow(unused)]
    reserved_5_bits_1: u8, // u(5), equal to 1
    pub bit_depth_luma_minus8: u8,          // u(3)
    #[wire(rename = "reserved_5_bits_1_chroma")]
    _reserved_5_bits_1: u8, // u(5), equal to 1
    pub bit_depth_chroma_minus8: u8,        // u(3)
    #[allow(unused)]
    num_of_sequence_parameter_ext: u8, // u(8)
    pub sequence_parameter_set_ext: Vec<ParameterSetInAvcDecoderConfigurationRecord<SpsExt>>,
}

impl SpsExtRelated {
    pub fn builder() -> SpsExtRelatedBuilder {
        SpsExtRelatedBuilder::default()
    }
}

#[derive(Debug, Default)]
pub struct SpsExtRelatedBuilder {
    chroma_format_idc: Option<ChromaFormatIdc>,
    bit_depth_luma_minus8: Option<u8>,
    bit_depth_chroma_minus8: Option<u8>,
    sequence_parameter_set_ext: Vec<ParameterSetInAvcDecoderConfigurationRecord<SpsExt>>,
}

impl SpsExtRelatedBuilder {
    pub fn chroma_format_idc(mut self, chroma_format_idc: ChromaFormatIdc) -> Self {
        self.chroma_format_idc = Some(chroma_format_idc);
        self
    }

    pub fn bit_depth_luma_minus8(mut self, bit_depth_luma_minus8: u8) -> Self {
        self.bit_depth_luma_minus8 = Some(bit_depth_luma_minus8);
        self
    }

    pub fn bit_depth_chroma_minus8(mut self, bit_depth_chroma_minus8: u8) -> Self {
        self.bit_depth_chroma_minus8 = Some(bit_depth_chroma_minus8);
        self
    }

    pub fn sequence_parameter_set_ext(
        mut self,
        sequence_parameter_set_ext: ParameterSetInAvcDecoderConfigurationRecord<SpsExt>,
    ) -> Self {
        self.sequence_parameter_set_ext
            .push(sequence_parameter_set_ext);
        self
    }

    pub fn build(self) -> SpsExtRelated {
        SpsExtRelated {
            reserved_6_bits_1: 1,
            chroma_format_idc: self
                .chroma_format_idc
                .unwrap_or(ChromaFormatIdc::Monochrome),
            reserved_5_bits_1: 1,
            bit_depth_luma_minus8: self.bit_depth_luma_minus8.unwrap_or(0),
            _reserved_5_bits_1: 1,
            bit_depth_chroma_minus8: self.bit_depth_chroma_minus8.unwrap_or(0),
            num_of_sequence_parameter_ext: self.sequence_parameter_set_ext.len() as u8,
            sequence_parameter_set_ext: self.sequence_parameter_set_ext,
        }
    }
}

/// @see Information technology - Coding of audio-visual objects Part 15:  Advanced Video Coding (AVC) file format
/// Section 5.2.4.1.1 Syntax
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "avc_decoder_configuration_record")]
#[wire_scope(nalu_length_size_byte)]
#[wire_scope(sps_count_byte)]
#[wire_transient(nalu_length, unit = "bytes")]
#[wire_transient(nalu_bytes)]
pub struct AvcDecoderConfigurationRecord {
    pub configuration_version: u8, // u(8), equal to 1
    #[wire(rename = "AVCProfileIndication")]
    pub avc_profile_indication: u8, // u(8)
    #[wire(hex)]
    pub profile_compatibility: u8, // u(8)
    #[wire(rename = "AVCLevelIndication")]
    pub avc_level_indication: u8, // u(8)
    #[allow(unused)]
    pub reserved_6_bits_1: u8, // u(6), equal to 1
    #[wire(rename = "lengthSizeMinusOne")]
    pub length_size_minus_one: u8, // u(2), in {0, 1, 3}
    #[allow(unused)]
    pub reserved_3_bits_1: u8, // u(3), equal to 1
    #[allow(unused)]
    #[wire(rename = "numOfSequenceParameterSets")]
    pub num_of_sequence_parameter_sets: u8, // u(5)
    pub sequence_parameter_sets: Vec<ParameterSetInAvcDecoderConfigurationRecord<Sps>>,
    #[allow(unused)]
    #[wire(rename = "numOfPictureParameterSets")]
    pub num_of_picture_parameter_sets: u8, // u(8)
    pub picture_parameter_sets: Vec<ParameterSetInAvcDecoderConfigurationRecord<Pps>>,
    pub sps_ext_related: Option<SpsExtRelated>,
}

impl From<(&Sps, &Pps)> for AvcDecoderConfigurationRecord {
    fn from((sps, pps): (&Sps, &Pps)) -> Self {
        let profile_idc = sps.profile_idc;
        let sps_ext_related = match profile_idc {
            100 | 110 | 122 | 144 => Some(
                SpsExtRelated::builder()
                    .chroma_format_idc(
                        sps.get_chroma_format_idc()
                            .unwrap_or(ChromaFormatIdc::Chroma420),
                    )
                    .bit_depth_chroma_minus8(
                        sps.get_bit_depth_chroma_minus8()
                            .and_then(|v| v.to_u8())
                            .unwrap_or(0),
                    )
                    .bit_depth_luma_minus8(
                        sps.get_bit_depth_luma_minus8()
                            .and_then(|v| v.to_u8())
                            .unwrap_or(0),
                    )
                    .build(),
            ),
            _ => None,
        };

        let sps_nalu = NalUnit::from(sps);
        let pps_nalu = NalUnit::from(pps);
        let compat = ((sps.constraint_set0_flag as u8) << 7)
            | ((sps.constraint_set1_flag as u8) << 6)
            | ((sps.constraint_set2_flag as u8) << 5)
            | ((sps.constraint_set3_flag as u8) << 4)
            | ((sps.constraint_set4_flag as u8) << 3)
            | ((sps.constraint_set5_flag as u8) << 2);

        Self {
            configuration_version: 1,
            avc_profile_indication: profile_idc,
            avc_level_indication: sps.level_idc,
            profile_compatibility: compat,
            length_size_minus_one: 3,
            reserved_3_bits_1: 0b111,
            reserved_6_bits_1: 0b111_111,
            num_of_sequence_parameter_sets: 1,
            sequence_parameter_sets: vec![ParameterSetInAvcDecoderConfigurationRecord {
                sequence_parameter_set_length: sps_nalu.encoded_len() as u16,
                parameter_set: sps.clone(),
            }],
            num_of_picture_parameter_sets: 1,
            picture_parameter_sets: vec![ParameterSetInAvcDecoderConfigurationRecord {
                sequence_parameter_set_length: pps_nalu.encoded_len() as u16,
                parameter_set: pps.clone(),
            }],
            sps_ext_related,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
    use wire_codec::{WireDecode, WireEncode};

    use super::*;

    #[test]
    fn test_avcc_high_profile_and_zero_copy_ebsp_roundtrip() {
        // Real High-profile (profile_idc = 100) SPS with emulation prevention byte `00 00 03`
        // + High-profile PPS with 8x8 transform extension (`more_rbsp_data` == true)
        let sps_ebsp = Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60,
        ]);
        let pps_ebsp = Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);

        let sps_nalu = NalUnit::decode_from_bytes(sps_ebsp.clone()).unwrap();
        // Zero-copy slice directly into `sps_ebsp` preserving wire EBSP `00 00 03`
        assert_eq!(sps_nalu.body.as_ref(), &sps_ebsp[1..]);
        assert_eq!(sps_nalu.encode_to_bytes().unwrap(), sps_ebsp);

        let pps_nalu = NalUnit::decode_from_bytes(pps_ebsp.clone()).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let chroma = sps
            .get_chroma_format_idc()
            .unwrap_or(ChromaFormatIdc::Chroma420);
        let pps = Pps::try_from((chroma, &pps_nalu)).unwrap();
        assert_eq!(sps.profile_idc, 100);
        assert_eq!(sps.get_video_width(), 1280);
        assert_eq!(sps.get_video_height(), 720);
        assert!(pps.more_data.is_some());

        let record = AvcDecoderConfigurationRecord::from((&sps, &pps));
        let wire = record.encode_to_bytes().unwrap();
        let decoded = AvcDecoderConfigurationRecord::decode_from_bytes(wire.clone()).unwrap();
        assert_eq!(decoded.avc_profile_indication, 100);
        assert_eq!(decoded.sequence_parameter_sets.len(), 1);
        assert_eq!(decoded.picture_parameter_sets.len(), 1);
        assert!(decoded.sps_ext_related.is_some());
        assert_eq!(decoded.encode_to_bytes().unwrap(), wire);
    }
}
