use wire_codec::WireSchema;

use crate::{
    errors::{H264CodecError, H264CodecResult},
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
    pub parameter_set: T,
}

impl<T: Clone> ParameterSetInAvcDecoderConfigurationRecord<T> {
    fn try_new<'a>(parameter_set: &'a T) -> H264CodecResult<Self>
    where
        NalUnit: From<&'a T>,
    {
        let length = NalUnit::from(parameter_set).encoded_len();
        let sequence_parameter_set_length = u16::try_from(length)
            .map_err(|_| H264CodecError::SyntaxError("parameter set exceeds 65535 bytes".into()))?;
        Ok(Self {
            sequence_parameter_set_length,
            parameter_set: parameter_set.clone(),
        })
    }
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sps_ext_related")]
#[wire_scope(chroma_format_byte)]
#[wire_scope(bit_depth_luma_byte)]
#[wire_scope(bit_depth_chroma_byte)]
#[wire_transient(reserved_6_bits_1)]
#[wire_transient(reserved_5_bits_1)]
#[wire_transient(reserved_5_bits_1_chroma)]
#[wire_transient(num_of_sequence_parameter_ext)]
#[wire_transient(nalu_length, unit = "bytes")]
#[wire_transient(nalu_bytes)]
pub struct SpsExtRelated {
    pub chroma_format_idc: ChromaFormatIdc,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    sequence_parameter_set_ext: Vec<SpsExt>,
}

impl SpsExtRelated {
    pub fn try_new(
        chroma_format_idc: ChromaFormatIdc,
        bit_depth_luma_minus8: u64,
        bit_depth_chroma_minus8: u64,
        sequence_parameter_set_ext: Vec<SpsExt>,
    ) -> H264CodecResult<Self> {
        fn depth(field: &str, value: u64) -> H264CodecResult<u8> {
            u8::try_from(value).ok().filter(|&n| n <= 7).ok_or_else(|| {
                H264CodecError::SyntaxError(format!("{field} exceeds 3 bits: {value}"))
            })
        }
        let ext = Self {
            chroma_format_idc,
            bit_depth_luma_minus8: depth("bit_depth_luma_minus8", bit_depth_luma_minus8)?,
            bit_depth_chroma_minus8: depth("bit_depth_chroma_minus8", bit_depth_chroma_minus8)?,
            sequence_parameter_set_ext,
        };
        ext.extension_count()?;
        Ok(ext)
    }

    fn extension_count(&self) -> H264CodecResult<u8> {
        u8::try_from(self.sequence_parameter_set_ext.len())
            .map_err(|_| H264CodecError::SyntaxError("too many SPS extensions in AvcC".into()))
    }

    pub fn bit_depth_luma_minus8(&self) -> u8 {
        self.bit_depth_luma_minus8
    }

    pub fn bit_depth_chroma_minus8(&self) -> u8 {
        self.bit_depth_chroma_minus8
    }

    pub fn extensions(&self) -> &[SpsExt] {
        &self.sequence_parameter_set_ext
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

impl AvcDecoderConfigurationRecord {
    /// Construct avcC from the advertised profile, compatibility and level bytes.
    /// The parameter sets can be absent when signalled out of band.
    pub fn try_from_parameter_sets(
        [profile, compatibility, level]: [u8; 3],
        sps: Option<&Sps>,
        pps: Option<&Pps>,
    ) -> H264CodecResult<Self> {
        let sps_ext_related = match profile {
            100 | 110 | 122 | 144 | 244 => {
                let fields = sps
                    .and_then(|s| s.profile_idc_related.as_ref())
                    .ok_or_else(|| {
                        H264CodecError::SyntaxError("missing high-profile SPS fields".into())
                    })?;
                Some(SpsExtRelated::try_new(
                    fields.chroma_format_idc,
                    fields.bit_depth_luma_minus8,
                    fields.bit_depth_chroma_minus8,
                    Vec::new(),
                )?)
            }
            _ => None,
        };

        Ok(Self {
            configuration_version: 1,
            avc_profile_indication: profile,
            avc_level_indication: level,
            profile_compatibility: compatibility,
            length_size_minus_one: 3,
            reserved_3_bits_1: 0b111,
            reserved_6_bits_1: 0b111_111,
            num_of_sequence_parameter_sets: u8::from(sps.is_some()),
            sequence_parameter_sets: sps
                .map(ParameterSetInAvcDecoderConfigurationRecord::try_new)
                .transpose()?
                .into_iter()
                .collect(),
            num_of_picture_parameter_sets: u8::from(pps.is_some()),
            picture_parameter_sets: pps
                .map(ParameterSetInAvcDecoderConfigurationRecord::try_new)
                .transpose()?
                .into_iter()
                .collect(),
            sps_ext_related,
        })
    }
}

impl TryFrom<(&Sps, &Pps)> for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;

    fn try_from((sps, pps): (&Sps, &Pps)) -> H264CodecResult<Self> {
        let compat = (u8::from(sps.constraint_set0_flag) << 7)
            | (u8::from(sps.constraint_set1_flag) << 6)
            | (u8::from(sps.constraint_set2_flag) << 5)
            | (u8::from(sps.constraint_set3_flag) << 4)
            | (u8::from(sps.constraint_set4_flag) << 3)
            | (u8::from(sps.constraint_set5_flag) << 2);

        Self::try_from_parameter_sets(
            [sps.profile_idc, compat, sps.level_idc],
            Some(sps),
            Some(pps),
        )
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
    use wire_codec::{NodeStatus, WireCodecError, WireDecode, WireEncode, WireInspect};

    use super::*;

    #[test]
    fn sps_extension_count_and_bit_depth_are_checked_before_encoding() {
        let ext = SpsExt {
            seq_parameter_set_id: 0,
            aux_format_idc: 0,
            aux_format_idc_related: None,
            additional_extension_flag: false,
        };
        let make = |luma, chroma, count| {
            SpsExtRelated::try_new(
                ChromaFormatIdc::Chroma444,
                luma,
                chroma,
                vec![ext.clone(); count],
            )
        };
        for count in [0, 1, 255] {
            let record = make(7, 6, count).unwrap();
            let encoded = record.encode_to_bytes().unwrap();
            assert_eq!(&encoded[..3], &[0xff, 0xff, 0xfe]);
            assert_eq!(usize::from(encoded[3]), count);
            let decoded = SpsExtRelated::decode_exact(encoded.clone()).unwrap();
            assert_eq!(decoded.bit_depth_luma_minus8(), 7);
            assert_eq!(decoded.bit_depth_chroma_minus8(), 6);
            assert_eq!(decoded.extensions().len(), count);
            assert_eq!(decoded.encode_to_bytes().unwrap(), encoded);
        }
        assert!(make(0, 0, 256).is_err());
        for value in [8, 256, u64::MAX] {
            assert!(make(value, 0, 0).is_err());
            assert!(make(0, value, 0).is_err());
        }
    }

    #[test]
    fn test_avcc_high_profile_and_zero_copy_ebsp_roundtrip() {
        // Real High-profile (profile_idc = 100) SPS with emulation prevention byte `00 00 03`
        // + High-profile PPS with 8x8 transform extension (`more_rbsp_data` == true)
        let sps_ebsp = Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60,
        ]);
        let pps_ebsp = Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);

        let sps_nalu = NalUnit::decode_exact(sps_ebsp.clone()).unwrap();
        // Zero-copy slice directly into `sps_ebsp` preserving wire EBSP `00 00 03`
        assert_eq!(sps_nalu.body.as_ref(), &sps_ebsp[1..]);
        assert_eq!(sps_nalu.encode_to_bytes().unwrap(), sps_ebsp);

        let pps_nalu = NalUnit::decode_exact(pps_ebsp.clone()).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let chroma = sps
            .get_chroma_format_idc()
            .unwrap_or(ChromaFormatIdc::Chroma420);
        let pps = Pps::try_from((chroma, &pps_nalu)).unwrap();
        assert_eq!(sps.profile_idc, 100);
        assert_eq!(sps.get_video_width(), 1280);
        assert_eq!(sps.get_video_height(), 720);
        assert!(pps.more_data.is_some());

        let record = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        let wire = record.encode_to_bytes().unwrap();
        let decoded = AvcDecoderConfigurationRecord::decode_exact(wire.clone()).unwrap();
        assert_eq!(decoded.avc_profile_indication, 100);
        assert_eq!(decoded.sequence_parameter_sets.len(), 1);
        assert_eq!(decoded.picture_parameter_sets.len(), 1);
        assert!(decoded.sps_ext_related.is_some());
        assert_eq!(decoded.encode_to_bytes().unwrap(), wire);

        let mut invalid = sps;
        invalid
            .profile_idc_related
            .as_mut()
            .unwrap()
            .bit_depth_luma_minus8 = 256;
        assert!(AvcDecoderConfigurationRecord::try_from((&invalid, &pps)).is_err());
    }

    #[test]
    fn round_trip_high444_predictive_avcc() {
        let wire = Bytes::from_static(&[
            0x01, 0xf4, 0x00, 0x0d, 0xff, 0xe1, 0x00, 0x1a, 0x67, 0xf4, 0x00, 0x0d, 0x91, 0x96,
            0x81, 0x41, 0x9f, 0x8d, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
            0x00, 0xf2, 0x3c, 0x50, 0xaa, 0x80, 0x01, 0x00, 0x05, 0x68, 0xce, 0x0f, 0x19, 0x20,
            0xff, 0xf8, 0xf8, 0x00,
        ]);
        let decoded = AvcDecoderConfigurationRecord::decode_exact(wire.clone()).unwrap();
        assert_eq!(decoded.avc_profile_indication, 244);
        let ext = decoded.sps_ext_related.as_ref().unwrap();
        assert_eq!(ext.chroma_format_idc, ChromaFormatIdc::Chroma444);
        assert_eq!(decoded.encode_to_bytes().unwrap(), wire);
    }

    #[test]
    fn high_profile_tail_truncation_and_non_high_profile_encode_validation() {
        let full_wire: &[u8] = &[
            0x01, 0x64, 0x00, 0x1f, 0xff, 0xe0, 0x00, // High profile (100), 0 SPS, 0 PPS
            0xfd, 0xf8, 0xf8, 0x00, // 4-byte SpsExtRelated
        ];

        // 0 trailing bytes -> omitted High-profile tail succeeds with None.
        let omitted = Bytes::copy_from_slice(&full_wire[..7]);
        let decoded = AvcDecoderConfigurationRecord::decode_exact(omitted.clone()).unwrap();
        assert!(decoded.sps_ext_related.is_none());
        let report_ok = AvcDecoderConfigurationRecord::inspect_bytes(omitted);
        assert!(report_ok.is_ok());

        // 1..=3 trailing bytes -> enters SpsExtRelated::decode_wire and fails with UnexpectedEof.
        for tail_len in 1..=3 {
            let truncated = Bytes::copy_from_slice(&full_wire[..7 + tail_len]);
            let err = AvcDecoderConfigurationRecord::decode_exact(truncated.clone()).unwrap_err();
            assert!(
                matches!(
                    err,
                    H264CodecError::Wire(WireCodecError::UnexpectedEof { .. })
                ),
                "expected UnexpectedEof for tail_len={tail_len}, got {err:?}"
            );
            let report = AvcDecoderConfigurationRecord::inspect_bytes(truncated);
            assert!(report.parsed.is_err());
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated),
                "expected truncated node in syntax tree for tail_len={tail_len}"
            );
        }

        // Encoding sps_ext_related with non-High profile (e.g. Baseline=66, Main=77) is rejected.
        let mut with_ext =
            AvcDecoderConfigurationRecord::decode_exact(Bytes::from_static(full_wire)).unwrap();
        assert!(with_ext.sps_ext_related.is_some());
        for bad_profile in [66u8, 77, 88] {
            with_ext.avc_profile_indication = bad_profile;
            let err = with_ext.encode_to_bytes().unwrap_err();
            assert!(matches!(err, H264CodecError::SyntaxError(_)));
        }
    }
}
