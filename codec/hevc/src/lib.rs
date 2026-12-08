//! Normative Zero-I/O ITU-T H.265 / HEVC codec structures built on [`wire_codec`]:
//! - **ITU-T H.265 §7.3.1.2**: 2-byte NAL unit header ([`nalu::HevcNaluHeader`], [`nalu::HevcNaluType`], zero-copy [`nalu::HevcNalUnit`])
//! - **ITU-T H.265 §7.3.2 & §7.3.3**: [`ptl::HevcProfileTierLevel`], [`params::HevcVps`], [`params::HevcSps`] (with conformance-window cropping), and [`params::HevcPps`]
//! - **ISO/IEC 14496-15 §8.3.3.1.2 & Annex E.3**: [`hvcc::HevcDecoderConfigurationRecord`] (`hvcC`) and RFC 6381 `hvc1.*` / `hev1.*` codec suffix formatting & parsing

pub mod errors;
pub mod hvcc;
pub mod nalu;
pub mod params;
pub mod ptl;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_codec::{WireDecode, WireEncode};

    use crate::{
        errors::HevcCodecError,
        hvcc::{HevcDecoderConfigurationRecord, HevcNaluLengthSize},
        nalu::{HevcNaluHeader, HevcNaluType},
        params::{HevcConformanceWindow, HevcPps, HevcSps, HevcVps},
        ptl::HevcProfileTierLevel,
    };

    #[test]
    fn test_hevc_nalu_header_and_forbidden_zero_and_temporal_id_validation() {
        let hdr = HevcNaluHeader::from_bytes([0x40, 0x01]).unwrap();
        assert_eq!(hdr.nal_unit_type, HevcNaluType::VpsNut);
        assert_eq!(hdr.to_bytes(), [0x40, 0x01]);

        assert!(HevcNaluType::IdrWRadl.is_vcl());
        assert!(HevcNaluType::IdrWRadl.is_irap());
        assert!(HevcNaluType::IdrWRadl.is_idr());

        assert!(matches!(
            HevcNaluHeader::from_bytes([0xC0, 0x01]),
            Err(HevcCodecError::NonZeroForbiddenBit)
        ));
        assert!(matches!(
            HevcNaluHeader::from_bytes([0x40, 0x00]),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
    }

    #[test]
    fn test_hevc_vps_sps_pps_conformance_crop_hvcc_and_rfc6381_roundtrip() {
        let ptl = HevcProfileTierLevel::default();
        assert_eq!(ptl.rfc6381_suffix(), "1.6.L120.B0");
        assert_eq!(
            "hvc1.1.6.L120.B0".parse::<HevcProfileTierLevel>().unwrap(),
            ptl
        );

        let vps = HevcVps {
            profile_tier_level: ptl,
            ..Default::default()
        };
        let mut sps = HevcSps::minimal_main(
            NonZeroU32::new(1920).unwrap(),
            NonZeroU32::new(1088).unwrap(),
            ptl,
        );
        sps.conformance_window = Some(HevcConformanceWindow {
            left_offset: 0,
            right_offset: 0,
            top_offset: 0,
            bottom_offset: 4,
        });
        let pps = HevcPps::default();

        let vps_nalu = vps.to_nalu().unwrap();
        let sps_nalu = sps.to_nalu().unwrap();
        let pps_nalu = pps.to_nalu().unwrap();

        let parsed_vps = HevcVps::from_nalu(&vps_nalu).unwrap();
        let parsed_sps = HevcSps::from_nalu(&sps_nalu).unwrap();
        let parsed_pps = HevcPps::from_nalu(&pps_nalu).unwrap();
        assert_eq!(parsed_vps, vps);
        assert_eq!(parsed_sps, sps);
        assert_eq!(parsed_pps, pps);
        assert_eq!(parsed_sps.cropped_width(), 1920);
        assert_eq!(parsed_sps.cropped_height(), 1080);

        let hvcc = HevcDecoderConfigurationRecord::from_parameter_sets(
            vec![vps_nalu.encode_to_bytes().unwrap()],
            vec![sps_nalu.encode_to_bytes().unwrap()],
            vec![pps_nalu.encode_to_bytes().unwrap()],
            &parsed_sps,
        );
        assert_eq!(hvcc.length_size, HevcNaluLengthSize::FourBytes);
        let hvcc_bytes = hvcc.encode_to_bytes().unwrap();
        assert_eq!(hvcc_bytes.len(), hvcc.encoded_len());
        let decoded_hvcc = HevcDecoderConfigurationRecord::decode_from_bytes(hvcc_bytes).unwrap();
        assert_eq!(decoded_hvcc, hvcc);
        assert_eq!(
            HevcSps::from_nalu(
                &decoded_hvcc
                    .first_nalu_of_type(HevcNaluType::SpsNut)
                    .unwrap()
            )
            .unwrap()
            .cropped_height(),
            1080
        );
    }
}
