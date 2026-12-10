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
        nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
        params::{HevcConformanceWindow, HevcMaxLayersMinus1, HevcPps, HevcSps, HevcVps},
        ptl::{HevcConstraintFlags, HevcProfileTierLevel},
    };

    #[test]
    fn test_hevc_nalu_header_and_forbidden_zero_and_temporal_id_validation() {
        let hdr = HevcNaluHeader::try_from([0x40, 0x01]).unwrap();
        assert_eq!(hdr.nal_unit_type, HevcNaluType::VpsNut);
        assert_eq!(<[u8; 2]>::from(hdr), [0x40, 0x01]);
        assert!(HevcNaluType::try_from(64u8).is_err());
        assert_eq!(u8::from(HevcNaluType::try_from(33u8).unwrap()), 33);
        assert!(HevcMaxLayersMinus1::try_from(64u8).is_err());
        assert!(HevcConstraintFlags::try_from(1u64 << 48).is_err());

        assert!(HevcNaluType::IdrWRadl.is_vcl());
        assert!(HevcNaluType::IdrWRadl.is_irap());
        assert!(HevcNaluType::IdrWRadl.is_idr());

        assert!(matches!(
            HevcNaluHeader::try_from([0xC0, 0x01]),
            Err(HevcCodecError::NonZeroForbiddenBit)
        ));
        assert!(matches!(
            HevcNaluHeader::try_from([0x40, 0x00]),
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

        let vps_nalu = HevcNalUnit::from(&vps);
        let sps_nalu = HevcNalUnit::from(&sps);
        let pps_nalu = HevcNalUnit::from(&pps);

        let parsed_vps = HevcVps::try_from(&vps_nalu).unwrap();
        let parsed_sps = HevcSps::try_from(&sps_nalu).unwrap();
        let parsed_pps = HevcPps::try_from(&pps_nalu).unwrap();
        assert_eq!(parsed_vps, vps);
        assert_eq!(parsed_sps, sps);
        assert_eq!(parsed_pps, pps);
        assert!(matches!(
            HevcPps::try_from(&sps_nalu),
            Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::PpsNut,
                actual: HevcNaluType::SpsNut,
            })
        ));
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
            HevcSps::try_from(
                decoded_hvcc
                    .first_nalu_of_type(HevcNaluType::SpsNut)
                    .unwrap()
            )
            .unwrap()
            .cropped_height(),
            1080
        );
    }

    #[test]
    fn test_hevc_sps_wire_inspect_ebsp_0x03_spans_and_invalid_field_pinning() {
        use std::borrow::Cow;
        use wire_codec::{
            BitCoding, BitHit, BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxValue, WireInspect,
        };

        let ptl = HevcProfileTierLevel::default();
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

        let nalu_bytes = HevcNalUnit::from(&sps).encode_to_bytes().unwrap();
        let report = HevcSps::inspect_bytes(nalu_bytes);
        assert_eq!(report.parsed.as_ref().ok(), Some(&sps));

        // Default PTL compatibility (0x6000_0000) & constraint flags (0xB000_0000_0000) contain
        // consecutive 0x00 bytes that require ITU-T 0x03 emulation-prevention bytes on the wire!
        assert!(
            !report.tree.ebsp_escapes.is_empty(),
            "expected 0x03 escape bytes in EBSP SPS NALU"
        );

        let nalu_type_node = report
            .tree
            .find_by_path("nalu_header.nal_unit_type")
            .unwrap();
        assert_eq!(nalu_type_node.span.start, BitPos::new(0, 1));
        assert_eq!(nalu_type_node.span.end, BitPos::new(0, 7));
        assert_eq!(nalu_type_node.meaning.as_deref(), Some("SPS_NUT"));

        let cflags = report
            .tree
            .find_by_path("sps_rbsp.profile_tier_level.general_constraint_indicator_flags")
            .unwrap();
        assert_eq!(cflags.span.effective_bits, 48);
        assert!(
            cflags.span.wire_bits() > 48,
            "48-bit constraint flags crossed 0x03 escapes so wire span ({}) must exceed 48",
            cflags.span.wire_bits()
        );

        // Clicking a 0x03 byte in Hex hits EmulationPreventionByte enclosed by PTL/SPS!
        let first_escape = report.tree.ebsp_escapes[0];
        assert!(matches!(
            report.tree.node_at_bit(BitPos::new(first_escape, 2)),
            BitHit::EmulationPreventionByte { byte, enclosing_node: Some(_) } if byte == first_escape
        ));

        let cropped = report
            .tree
            .find_by_path("sps_rbsp.cropped_resolution")
            .unwrap();
        assert_eq!(cropped.span.effective_bits, 0);
        assert_eq!(cropped.role(), wire_codec::FieldRole::Computed);
        assert_eq!(cropped.value, SyntaxValue::Text(Cow::Borrowed("1920x1080")));

        let cw_flag = report
            .tree
            .find_by_path("sps_rbsp.conformance_window_flag")
            .unwrap();
        assert_eq!(cw_flag.role(), wire_codec::FieldRole::Transient);
        assert_eq!(HevcSps::SCHEMA.name(), "hevc_sps_nalu");

        // Synthesize an invalid SPS where `sps_seq_parameter_set_id` = ue(20) (> 15 normative limit)
        let mut bw = MsbBitWriter::new();
        bw.write_bits(4, 0).unwrap(); // vps_id = 0
        bw.write_bits(3, 0).unwrap(); // max_sub_layers_minus1 = 0
        bw.write_bit(true); // nesting = 1
        ptl.write_rbsp(&mut bw, Default::default()).unwrap();
        bw.write_ue(20).unwrap(); // INVALID sps_id = 20 (> 15)!
        bw.write_ue(1).unwrap();
        bw.write_rbsp_trailing_bits();
        let bad_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::SpsNut),
            bw.into_ebsp_bytes(),
        )
        .encode_to_bytes()
        .unwrap();

        let bad_report = HevcSps::inspect_bytes(bad_nalu);
        assert!(bad_report.parsed.is_err());
        // Preceding PTL must still be completely intact!
        assert_eq!(
            bad_report
                .tree
                .find_by_path("sps_rbsp.profile_tier_level")
                .unwrap()
                .status,
            NodeStatus::Ok
        );
        // Failing `sps_seq_parameter_set_id` must be recorded with raw value 20, Ue coding, and Invalid status!
        let bad_sps_id = bad_report
            .tree
            .find_by_path("sps_rbsp.sps_seq_parameter_set_id")
            .unwrap();
        assert_eq!(bad_sps_id.status, NodeStatus::Invalid);
        assert_eq!(bad_sps_id.coding, BitCoding::Ue);
        assert_eq!(bad_sps_id.value, SyntaxValue::UInt(20));
        assert_eq!(bad_report.tree.diagnostics[0].node_id, bad_sps_id.id);
    }
}
